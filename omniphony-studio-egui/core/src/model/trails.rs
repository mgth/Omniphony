//! The trail an object leaves in the scene.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// One recorded trail sample (`trails.js` point record).
#[derive(Clone, Debug)]
pub struct TrailPoint {
    /// Normalised ADM position.
    pub adm: [f64; 3],
    pub t: Instant,
    pub rms_dbfs: Option<f64>,
    pub gain_db: Option<i32>,
    pub direct_speaker_index: Option<u32>,
}

/// Per-object trail ring (`sourceTrails`): at most 240 points, one every
/// 70 ms at most; the TTL is applied when drawing.
#[derive(Default, Debug)]
pub struct Trail {
    pub points: VecDeque<TrailPoint>,
    pub last_point_at: Option<Instant>,
}

pub(crate) const TRAIL_MIN_POINT_INTERVAL: Duration = Duration::from_millis(70);
pub(crate) const TRAIL_MAX_POINTS: usize = 240;
