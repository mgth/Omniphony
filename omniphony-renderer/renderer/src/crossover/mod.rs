pub mod bands;
pub mod bank;
pub mod filter;
pub mod fir;

pub use bands::{FreqBand, compute_bands, compute_bands_without_bass_limits, has_bass_limits};
pub use bank::{CrossoverBank, CrossoverStates};
pub use filter::{BiquadState, LANES, LR4CrossoverBank, LaneStates, SmallBands};
pub use fir::{FirCrossoverBank, FirCrossoverSpec, FirCrossoverState};

#[cfg(test)]
mod validation;
