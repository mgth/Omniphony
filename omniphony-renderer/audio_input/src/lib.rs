//! The renderer's audio input, as a host's controls and its clients see it
//! ([`control`]), and the PipeWire formats and parameters the sink input is
//! published with ([`pipewire_pods`]); and the sync host's capture: the
//! pipe or file reader ([`reader`]), the PipeWire sink it may own
//! ([`own_sink`]) with the carrier it may take there ([`carrier`]), and
//! the pacing of its cycle ([`cycle_wait`]).

#[cfg(target_os = "linux")]
pub mod carrier;
pub mod control;
pub mod cycle_wait;
#[cfg(target_os = "linux")]
pub mod own_sink;
pub mod pcm;
#[cfg(target_os = "linux")]
pub mod pipewire_pods;
pub mod reader;

pub use control::{
    AppliedAudioInputState, CARRIER_MAX_CHANNELS, CARRIER_MIN_CHANNELS, InputBackend, InputControl,
    InputMode,
};
