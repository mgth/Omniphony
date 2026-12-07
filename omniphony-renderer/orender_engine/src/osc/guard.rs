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
//! applied in order after one check. A control that changes what the guard
//! validated (a profile operation, a reload, a save, the engine's lifecycle)
//! may only be last: edits for another profile are sent after the switch,
//! on their own, guarded by the pair `/state/profiles` publishes once that
//! profile is active. The guard decides whether the bundle is applied at
//! all; a control in it that is refused on its own (`invalid_arguments`,
//! `not_allowed`) is reported as usual and does not undo the ones before it.
//!
//! The check runs on the control path, never on the audio thread: it reads
//! one counter under the profiles' lock and allocates nothing until the
//! refusal's message.

use rosc::{OscBundle, OscMessage, OscPacket, OscTime, OscType};
use runtime_control::osc_contract;

/// What a guarded bundle is checked against, read by the dispatch thread
/// when the bundle arrives.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Current {
    pub instance_epoch: i32,
    pub profile_generation: u32,
    /// The engine is about to restart, stand by or stop: whatever a guard
    /// validated ends with it, and no guard is current until the next
    /// instance answers.
    pub ending: bool,
    /// The engine's clock, as an OSC timetag.
    pub now: OscTime,
}

/// The OSC timetag that means "at once".
const IMMEDIATELY: OscTime = OscTime {
    seconds: 0,
    fractional: 1,
};

/// How much of an offending address a refusal quotes: the refusal must stay
/// small enough to be sent whatever the request's size.
const QUOTED_ADDRESS_MAX: usize = 64;

/// Ask the CLI for a restart from config, which discards the live state.
/// The profile generation moves first: a guarded bundle arriving before the
/// restart is refused as stale rather than applied and then lost. Every
/// restart from config the dispatch thread asks for goes through here.
pub(crate) fn request_restart_from_config(control: &renderer::live_params::RendererControl) {
    control.set_profiles_info(control.profiles_info());
    sys::shutdown::request_restart_from_config();
}

/// Whether the engine is about to end what any guard validated: a restart
/// from config or a standby pending, or a shutdown in a host that acts on
/// one. An embedded host leaves a quit's shutdown flag set and goes on
/// running (its player owns the lifecycle), so there the flag ends nothing.
pub(crate) fn ending(
    restart_pending: bool,
    standby_pending: bool,
    shutdown_requested: bool,
    restartable: bool,
) -> bool {
    restart_pending || standby_pending || (shutdown_requested && restartable)
}

/// Closes the listener of one sender to guarded bundles while what they
/// would change is being captured or torn down: a standby's handoff, and the
/// sender's teardown (a quit, a restart, an embedded host destroying its
/// engine), from before the live state is captured until the listener has
/// exited. Opened again when a listener starts (a resume, which moves the
/// generation first). A bundle being applied when it closes is waited for,
/// so the capture holds all of it or none.
#[derive(Default)]
pub(crate) struct GuardGate {
    closed: std::sync::atomic::AtomicBool,
    applying: std::sync::Mutex<()>,
}

impl GuardGate {
    /// Refuse every guarded bundle from now on, once the one being applied,
    /// if any, is done.
    pub(crate) fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(self.applying());
    }

    pub(crate) fn open(&self) {
        self.closed
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Held from a guarded bundle's check to the end of its controls; ask
    /// [`is_closed`](Self::is_closed) once holding it.
    pub(crate) fn applying(&self) -> std::sync::MutexGuard<'_, ()> {
        self.applying.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Whether `bundle` goes to the guard: it holds a guard anywhere, at any
/// depth. A guard that does not open it is refused there, before anything
/// in the bundle (head tracking included) is applied.
pub(crate) fn holds_guard(bundle: &OscBundle) -> bool {
    bundle.content.iter().any(|packet| match packet {
        OscPacket::Message(m) => m.addr == osc_contract::CONTROL_GUARD,
        OscPacket::Bundle(inner) => holds_guard(inner),
    })
}

/// Why a guarded bundle is refused, whole.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// A `CONTROL_ERROR_*` code.
    pub code: &'static str,
    pub message: String,
}

/// Check a guarded bundle against what is current. `unconsumed` is what the
/// datagram or frame held after the bundle decoded: a bundle cut short
/// decodes as its first elements, and none of them is applied. `Ok` gives
/// the controls to apply, in order; every one of them is a plain
/// `/omniphony/control/…` message, and only the last may end what the guard
/// validated. A bundle that is not well formed is refused as invalid before
/// its guard is compared, so that a stale one and a malformed one are told
/// apart.
pub(crate) fn check<'a>(
    bundle: &'a OscBundle,
    unconsumed: &[u8],
    current: Current,
) -> Result<impl Iterator<Item = &'a OscMessage>, Refusal> {
    let invalid = |message: String| Refusal {
        code: osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS,
        message,
    };
    if !unconsumed.is_empty() {
        return Err(invalid(format!(
            "the guarded bundle did not decode whole ({} bytes left over)",
            unconsumed.len()
        )));
    }
    let Some(OscPacket::Message(guard)) = bundle.content.first() else {
        return Err(invalid("a guarded bundle starts with its guard".into()));
    };
    if guard.addr != osc_contract::CONTROL_GUARD {
        return Err(invalid(
            "a guard opens its bundle; found elsewhere it guards nothing".into(),
        ));
    }
    let [OscType::Int(epoch), OscType::Int(generation)] = guard.args[..] else {
        return Err(invalid(
            "the guard takes [instance_epoch (int), profile_generation (int)]".into(),
        ));
    };
    if bundle.timetag != IMMEDIATELY && later(bundle.timetag, current.now) {
        return Err(invalid(
            "a guarded bundle is applied on receipt: a timetag in the future is refused".into(),
        ));
    }
    let controls = &bundle.content[1..];
    for (i, packet) in controls.iter().enumerate() {
        match packet {
            OscPacket::Message(msg) if guardable(&msg.addr) => {
                if ends_what_is_guarded(&msg.addr) && i + 1 != controls.len() {
                    return Err(invalid(format!(
                        "{} changes what the guard validated: only the bundle's last control \
                         may",
                        quoted(&msg.addr)
                    )));
                }
            }
            OscPacket::Message(msg) => {
                return Err(invalid(format!(
                    "{} cannot be guarded: a guarded bundle holds controls only",
                    quoted(&msg.addr)
                )));
            }
            OscPacket::Bundle(_) => {
                return Err(invalid("a guarded bundle does not nest bundles".into()));
            }
        }
    }
    // The generation is a u32 count carried in an OSC int: compared as the
    // same 32 bits.
    let generation_now = current.profile_generation as i32;
    if current.ending {
        return Err(Refusal {
            code: osc_contract::CONTROL_ERROR_STALE_DESTINATION,
            message: "not applied: the engine is restarting or stopping".into(),
        });
    }
    if epoch != current.instance_epoch || generation != generation_now {
        return Err(Refusal {
            code: osc_contract::CONTROL_ERROR_STALE_DESTINATION,
            message: format!(
                "not applied: validated for engine {epoch} and profile generation \
                 {generation}, the current ones are {} and {generation_now}",
                current.instance_epoch
            ),
        });
    }
    Ok(controls.iter().filter_map(|packet| match packet {
        OscPacket::Message(msg) => Some(msg),
        OscPacket::Bundle(_) => None,
    }))
}

/// Whether timetag `a` is later than `b`.
fn later(a: OscTime, b: OscTime) -> bool {
    (a.seconds, a.fractional) > (b.seconds, b.fractional)
}

/// At most [`QUOTED_ADDRESS_MAX`] bytes of `address`, cut on a character.
fn quoted(address: &str) -> &str {
    if address.len() <= QUOTED_ADDRESS_MAX {
        return address;
    }
    let mut end = QUOTED_ADDRESS_MAX;
    while !address.is_char_boundary(end) {
        end -= 1;
    }
    &address[..end]
}

/// A control a guarded bundle may carry: one the dispatch thread applies as
/// a control (not the listener's own requests, which are answered apart).
fn guardable(address: &str) -> bool {
    address.starts_with("/omniphony/control/")
        && address != osc_contract::CONTROL_GUARD
        && address != osc_contract::CONTROL_STATE_REFRESH
        && address != osc_contract::CONTROL_MEASUREMENT
}

/// A control after which what the guard validated may no longer hold: a
/// profile operation (it moves the generation, and a refused switch leaves
/// the old profile active), a reload, a save, or the engine's own lifecycle.
/// Edits placed after one would land on whatever it left, or, after a save,
/// stay unsaved while the client takes the bundle as saved; so it may only
/// be last.
fn ends_what_is_guarded(address: &str) -> bool {
    [
        osc_contract::CONTROL_PROFILE_SWITCH,
        osc_contract::CONTROL_PROFILE_CREATE,
        osc_contract::CONTROL_PROFILE_DELETE,
        osc_contract::CONTROL_PROFILE_RENAME,
        osc_contract::CONTROL_RELOAD_CONFIG,
        // It writes what the bundle has set so far: nothing may follow.
        osc_contract::CONTROL_SAVE_CONFIG,
        osc_contract::CONTROL_RESTART,
        osc_contract::CONTROL_QUIT,
        osc_contract::CONTROL_YIELD_PORT,
        osc_contract::CONTROL_RESUME,
    ]
    .contains(&address)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Closing waits for the bundle being applied, and refuses from then
    /// on; a listener that starts opens it again.
    #[test]
    fn closing_the_gate_waits_for_the_bundle_being_applied() {
        let gate = std::sync::Arc::new(GuardGate::default());
        let applying = gate.applying();
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closer = {
            let (gate, closed) = (gate.clone(), closed.clone());
            std::thread::spawn(move || {
                gate.close();
                closed.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !closed.load(std::sync::atomic::Ordering::SeqCst),
            "the capture waits for the bundle in progress"
        );
        drop(applying);
        closer.join().unwrap();
        let _next = gate.applying();
        assert!(gate.is_closed());
        drop(_next);
        gate.open();
        assert!(!gate.is_closed());
    }

    const NOW: OscTime = OscTime {
        seconds: 4_000_000_000,
        fractional: 0,
    };

    fn current(instance_epoch: i32, profile_generation: u32) -> Current {
        Current {
            instance_epoch,
            profile_generation,
            ending: false,
            now: NOW,
        }
    }

    fn message(addr: &str, args: Vec<OscType>) -> OscPacket {
        OscPacket::Message(OscMessage {
            addr: addr.into(),
            args,
        })
    }

    fn at(timetag: OscTime, content: Vec<OscPacket>) -> OscBundle {
        OscBundle { timetag, content }
    }

    fn bundle(content: Vec<OscPacket>) -> OscBundle {
        at(IMMEDIATELY, content)
    }

    fn guard(epoch: i32, generation: i32) -> OscPacket {
        message(
            osc_contract::CONTROL_GUARD,
            vec![OscType::Int(epoch), OscType::Int(generation)],
        )
    }

    fn switch() -> OscPacket {
        message(
            osc_contract::CONTROL_PROFILE_SWITCH,
            vec![OscType::String("b".into())],
        )
    }

    fn edit() -> OscPacket {
        message(
            osc_contract::CONTROL_ROOM_RATIO_REAR,
            vec![OscType::Float(2.0)],
        )
    }

    /// What becomes of `bundle` checked against `current`.
    fn code(bundle: &OscBundle, current: Current) -> &'static str {
        match check(bundle, &[], current) {
            Ok(_) => "applied",
            Err(refusal) => refusal.code,
        }
    }

    /// Current guard: the controls after it, in order. A stale epoch or
    /// generation, or an engine about to restart or stop: none, as stale.
    /// Generations past `i32::MAX` compare as the int the client was sent.
    #[test]
    fn a_guard_lets_its_controls_through_only_while_current() {
        let controls = vec![guard(7, 3), edit(), switch()];
        let current_bundle = bundle(controls.clone());
        let applied: Vec<&str> = check(&current_bundle, &[], current(7, 3))
            .unwrap()
            .map(|m| m.addr.as_str())
            .collect();
        assert_eq!(
            applied,
            [
                osc_contract::CONTROL_ROOM_RATIO_REAR,
                osc_contract::CONTROL_PROFILE_SWITCH
            ]
        );
        let stale = osc_contract::CONTROL_ERROR_STALE_DESTINATION;
        assert_eq!(code(&current_bundle, current(8, 3)), stale);
        assert_eq!(code(&current_bundle, current(7, 4)), stale);
        let ending = Current {
            ending: true,
            ..current(7, 3)
        };
        assert_eq!(code(&current_bundle, ending), stale);
        assert_eq!(
            code(&bundle(vec![guard(7, -1)]), current(7, u32::MAX)),
            "applied"
        );
        // A timetag not in the future: applied, as an immediate one is.
        assert_eq!(
            code(&at(NOW, vec![guard(7, 3), edit()]), current(7, 3)),
            "applied"
        );
    }

    /// A bundle that is not a well-formed guarded one is refused whole, as
    /// invalid, before its guard is compared: one cut short, arguments
    /// missing or of another type, a timetag in the future, a nested
    /// bundle, something that is not a control, a request the listener
    /// answers apart, a guard elsewhere than first, or a control that
    /// changes what the guard validated followed by another.
    #[test]
    fn a_malformed_guarded_bundle_is_refused_whole() {
        let later = OscTime {
            seconds: NOW.seconds + 60,
            fractional: 0,
        };
        let cases = [
            bundle(vec![message(
                osc_contract::CONTROL_GUARD,
                vec![OscType::Int(7)],
            )]),
            bundle(vec![message(
                osc_contract::CONTROL_GUARD,
                vec![OscType::Int(7), OscType::Float(3.0)],
            )]),
            bundle(vec![
                message(
                    osc_contract::CONTROL_GUARD,
                    vec![OscType::Int(7), OscType::Int(3), OscType::Int(0)],
                ),
                edit(),
            ]),
            at(later, vec![guard(7, 3), edit()]),
            bundle(vec![
                guard(7, 3),
                edit(),
                OscPacket::Bundle(bundle(vec![edit()])),
            ]),
            bundle(vec![guard(7, 3), message(osc_contract::REGISTER, vec![])]),
            bundle(vec![guard(7, 3), guard(7, 3)]),
            bundle(vec![edit(), guard(7, 3)]),
            bundle(vec![
                edit(),
                OscPacket::Bundle(bundle(vec![guard(7, 3), edit()])),
            ]),
            bundle(vec![
                guard(7, 3),
                message(osc_contract::CONTROL_STATE_REFRESH, vec![]),
            ]),
            bundle(vec![
                guard(7, 3),
                message(osc_contract::CONTROL_MEASUREMENT, vec![]),
            ]),
            bundle(vec![guard(7, 3), switch(), edit()]),
            bundle(vec![
                guard(7, 3),
                message(osc_contract::CONTROL_RELOAD_CONFIG, vec![]),
                edit(),
            ]),
            bundle(vec![
                guard(7, 3),
                message(osc_contract::CONTROL_SAVE_CONFIG, vec![]),
                edit(),
            ]),
        ];
        for malformed in cases {
            // Stale as well: malformed is said first.
            assert_eq!(
                code(&malformed, current(8, 4)),
                osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS,
                "{malformed:?}"
            );
            assert!(holds_guard(&malformed), "{malformed:?}");
        }
        // Whole, but with bytes left over that did not decode.
        let whole = bundle(vec![guard(7, 3), edit()]);
        let cut = check(&whole, &[0; 44], current(7, 3));
        assert_eq!(
            cut.err().map(|r| r.code),
            Some(osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS)
        );
        assert!(!holds_guard(&bundle(vec![edit()])));
        assert!(!holds_guard(&bundle(vec![])));
    }

    /// What ends every guard: a pending restart or standby anywhere; a
    /// shutdown request only where the host acts on it (the CLI), not in an
    /// embedded host, which keeps running after a quit's flag is set.
    #[test]
    fn only_what_ends_the_engine_ends_its_guards() {
        assert!(!ending(false, false, false, true));
        assert!(ending(true, false, false, true));
        assert!(ending(false, true, false, false));
        assert!(ending(false, false, true, true));
        assert!(!ending(false, false, true, false));
    }

    /// A refusal quotes at most a bounded part of the offending address, so
    /// it can be sent whatever the request's size.
    #[test]
    fn a_refusal_stays_small_whatever_the_address() {
        let long = format!("/x{}", "é".repeat(40_000));
        let refused = check(
            &bundle(vec![guard(7, 3), message(&long, vec![])]),
            &[],
            current(7, 3),
        )
        .err()
        .unwrap();
        assert!(refused.message.len() < 200, "{}", refused.message.len());
    }
}
