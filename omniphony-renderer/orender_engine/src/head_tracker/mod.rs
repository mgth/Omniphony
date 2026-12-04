//! Head-tracker hardware through the `omniphony-tracker` helper.
//!
//! Tracker hardware (the Waves Nx over Bluetooth LE, Sony's Head Tracker app
//! over its local UDP port) stays out of the engine's address space: a
//! separate executable talks to it and prints poses on its stdout.
//!
//! - [`protocol`]: the helper's stdout lines (`P x y z w`, `S {json}`).
//! - [`resolve`]: where the helper executable is looked for.
//! - [`protection`]: whether a service may trust the helper installed next
//!   to it (its permissions).
//!
//! Nothing here starts the helper yet: the supervisor that does comes next.

pub mod protection;
pub mod protocol;
pub mod resolve;
