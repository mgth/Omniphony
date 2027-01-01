//! What the output core publishes for display and diagnostics.
//!
//! One relaxed store per field per callback; readers (OSC, Studio, the diag
//! plot) poll whenever they like. Floats are stored as bits. The exceptions
//! are the heard origin and the next cycle, which the host acts on: they are
//! stored with `Release` and read with `Acquire`, and must stay so.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use audio_sync::{Phase, Telemetry};

/// See the [module docs](self).
#[derive(Debug, Default)]
pub struct SyncTelemetry {
    phase: AtomicU8,
    target_ms: AtomicU64,
    latency_ms: AtomicU64,
    error_ms: AtomicU64,
    floor_ms: AtomicU64,
    source_ppm: AtomicU64,
    device_ppm: AtomicU64,
    feedforward_ppm: AtomicU64,
    correction_ppm: AtomicU64,
    realigns: AtomicU64,
    underruns: AtomicU64,
    source_rephases: AtomicU64,
    clock_mismatch: AtomicU8,
    /// Ring reads that came up short after the servo had planned them: a
    /// planning bug or a ring the producer rewound; zero in normal running.
    short_reads: AtomicU64,
    paced_demand_frames: AtomicU64,
    next_cycle: AtomicU64,
    /// See [`SyncTelemetry::heard_frame`].
    heard_origin: AtomicU64,
    heard_rate: AtomicU64,
}

/// A consistent-enough copy for display.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SyncSnapshot {
    pub phase: u8,
    /// The latency the servo holds: the configured target, or more when the
    /// pipeline cannot sustain it. `None` before the first callback.
    pub target_ms: Option<f64>,
    pub latency_ms: Option<f64>,
    pub error_ms: f64,
    pub floor_ms: f64,
    pub source_ppm: f64,
    pub device_ppm: f64,
    pub feedforward_ppm: f64,
    pub correction_ppm: f64,
    pub realigns: u64,
    pub underruns: u64,
    pub source_rephases: u64,
    pub clock_mismatch: bool,
    pub short_reads: u64,
    /// A device-paced source: the most source frames one callback has asked
    /// the ring for; 0 before the first callback and for a clocked source.
    pub paced_demand_frames: f64,
}

fn put(a: &AtomicU64, v: f64) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

fn get(a: &AtomicU64) -> f64 {
    f64::from_bits(a.load(Ordering::Relaxed))
}

/// Codes for [`SyncSnapshot::phase`].
pub const PHASE_STARTING: u8 = 0;
pub const PHASE_RUNNING: u8 = 1;
pub const PHASE_REALIGNING: u8 = 2;

impl SyncTelemetry {
    pub fn new() -> Self {
        let t = Self::default();
        put(&t.target_ms, f64::NAN);
        put(&t.latency_ms, f64::NAN);
        put(&t.heard_origin, f64::NAN);
        t
    }

    /// The cycle that starts at `t_s` reads the ring from frame
    /// `play_position`, and what it reads is heard `heard_delay_s` later; the
    /// ring plays at `rate` frames a second.
    ///
    /// Kept as one number, the ring frame heard at time 0 of the reference
    /// clock, so that a reader never pairs one cycle's time with another's
    /// position. It is released: who reads it also sees what came before the
    /// cycle, that the output had started for one.
    pub fn publish_heard(&self, t_s: f64, play_position: f64, heard_delay_s: f64, rate: f64) {
        put(&self.heard_rate, rate);
        let origin = play_position - (t_s + heard_delay_s) * rate;
        self.heard_origin.store(origin.to_bits(), Ordering::Release);
    }

    /// The ring frame the listener hears at `now_s` on the reference clock
    /// (fractional, and negative before the first frame is out); `None`
    /// before the first cycle.
    pub fn heard_frame(&self, now_s: f64) -> Option<f64> {
        let origin = f64::from_bits(self.heard_origin.load(Ordering::Acquire));
        (!origin.is_nan()).then(|| origin + now_s * get(&self.heard_rate))
    }

    pub(crate) fn publish(&self, phase: Phase, t: &Telemetry) {
        let code = match phase {
            Phase::Starting => PHASE_STARTING,
            Phase::Running => PHASE_RUNNING,
            Phase::Realigning => PHASE_REALIGNING,
        };
        self.phase.store(code, Ordering::Relaxed);
        put(&self.target_ms, t.target_s * 1e3);
        put(&self.latency_ms, t.latency_s.map_or(f64::NAN, |l| l * 1e3));
        put(&self.error_ms, t.error_s * 1e3);
        put(&self.floor_ms, t.latency_floor_s * 1e3);
        put(&self.source_ppm, t.source_ppm);
        put(&self.device_ppm, t.device_ppm);
        put(&self.feedforward_ppm, t.feedforward_ppm);
        put(&self.correction_ppm, t.correction_ppm);
        self.realigns.store(t.realigns, Ordering::Relaxed);
        self.underruns.store(t.underruns, Ordering::Relaxed);
        self.source_rephases
            .store(t.source_rephases, Ordering::Relaxed);
        self.clock_mismatch
            .store(t.clock_mismatch as u8, Ordering::Relaxed);
        put(&self.paced_demand_frames, t.paced_demand_frames);
    }

    /// Publish after the ring read and the updated demand, including
    /// cycles too short of data to play.
    pub(crate) fn publish_next_cycle(&self, next_s: f64) {
        self.next_cycle.store(next_s.to_bits(), Ordering::Release);
    }

    /// Estimated start of the next device-paced callback on the reference
    /// clock, or zero before the first cycle. Read before rechecking room.
    pub fn next_cycle_s(&self) -> f64 {
        f64::from_bits(self.next_cycle.load(Ordering::Acquire))
    }

    pub(crate) fn note_short_read(&self) {
        self.short_reads.fetch_add(1, Ordering::Relaxed);
    }

    /// Largest device-paced read including lookahead, in source frames.
    pub fn paced_demand_frames(&self) -> f64 {
        get(&self.paced_demand_frames)
    }

    /// Read the gap count without loading the rest of the snapshot.
    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> SyncSnapshot {
        let latency = get(&self.latency_ms);
        let target = get(&self.target_ms);
        SyncSnapshot {
            phase: self.phase.load(Ordering::Relaxed),
            target_ms: (!target.is_nan()).then_some(target),
            latency_ms: (!latency.is_nan()).then_some(latency),
            error_ms: get(&self.error_ms),
            floor_ms: get(&self.floor_ms),
            source_ppm: get(&self.source_ppm),
            device_ppm: get(&self.device_ppm),
            feedforward_ppm: get(&self.feedforward_ppm),
            correction_ppm: get(&self.correction_ppm),
            realigns: self.realigns.load(Ordering::Relaxed),
            underruns: self.underruns(),
            source_rephases: self.source_rephases.load(Ordering::Relaxed),
            clock_mismatch: self.clock_mismatch.load(Ordering::Relaxed) != 0,
            short_reads: self.short_reads.load(Ordering::Relaxed),
            paced_demand_frames: self.paced_demand_frames(),
        }
    }
}
