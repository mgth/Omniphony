//! Renderer fixtures for tests, in this crate and downstream (feature
//! `test-support`, enabled from `[dev-dependencies]` only).
//!
//! [`RendererSpec`] deliberately declares no default: a host takes every
//! value from its config. A test only cares about the few values it is about,
//! so it starts from [`spec`] and overrides those:
//!
//! ```ignore
//! let r = SpatialRenderer::new(RendererSpec {
//!     distance_model: DistanceModel::None,
//!     ..test_support::spec(layout)
//! })?;
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::live_params::{LiveEvaluationMode, PreferredEvaluationMode, RendererControl};
use crate::spatial_renderer::{RendererSpec, SpatialRenderer};
use crate::spatial_vbap::{DistanceModel, VbapTableMode};
use crate::speaker_layout::{Speaker, SpeakerLayout};

/// How long a test waits for a background thread before it calls it a hang.
///
/// Those threads are in the idle scheduling class (`background_pool`): next to
/// busy ones, a build of a few milliseconds can take them the better part of a
/// minute, and nothing says they get a core before the other tests of the
/// binary are done, three minutes on a CI runner. Only a real hang lasts
/// longer than this, and one leaves the CI jobs (an hour at least, half of it
/// used) the time to report it.
const HANG_GUARD: Duration = Duration::from_secs(600);

/// The same once a wait of this process has failed. A worker that is dead for
/// one test is often dead for all: at ten minutes each, the job would be
/// killed before the harness prints why they failed.
const HANG_GUARD_AFTER_A_HANG: Duration = Duration::from_secs(20);

static HUNG: AtomicBool = AtomicBool::new(false);

/// Bounds a test's wait for a background thread: started before the wait,
/// checked on every turn of it.
pub struct HangGuard {
    since: Instant,
}

impl HangGuard {
    pub fn start() -> Self {
        Self {
            since: Instant::now(),
        }
    }

    /// Panics, naming `what` is waited for, once the wait can only be a hang.
    #[track_caller]
    pub fn check(&self, what: impl std::fmt::Display) {
        let limit = if HUNG.load(Ordering::Relaxed) {
            HANG_GUARD_AFTER_A_HANG
        } else {
            HANG_GUARD
        };
        let waited = self.since.elapsed();
        if waited >= limit {
            HUNG.store(true, Ordering::Relaxed);
            panic!("still waiting after {} s: {what}", waited.as_secs());
        }
    }
}

/// The spec most tests render with: 48 kHz, a 21 × 21 × 9 (+ 9 below)
/// cartesian table with position interpolation, linear distance model, the
/// default room ratios, no gain automation, no distance diffusion.
pub fn spec(speaker_layout: SpeakerLayout) -> RendererSpec {
    RendererSpec {
        speaker_layout,
        sample_rate: 48_000,
        az_res_deg: 1,
        el_res_deg: 1,
        spread_resolution: 0.0,
        distance_max: 2.0,
        table_mode: VbapTableMode::Cartesian {
            x_size: 21,
            y_size: 21,
            z_size: 9,
            z_neg_size: 9,
        },
        allow_negative_z: false,
        vbap_position_interpolation: true,
        distance_model: DistanceModel::Linear,
        spread_from_distance: false,
        spread_distance_range: 1.0,
        spread_distance_curve: 1.0,
        spread_min: 0.0,
        spread_max: 1.0,
        log_object_positions: false,
        room_ratio: [1.0, 2.0, 0.5],
        room_ratio_rear: 2.0,
        room_ratio_lower: 0.5,
        room_ratio_center_blend: 0.0,
        master_gain_db: 0.0,
        auto_gain: false,
        use_loudness: false,
        distance_diffuse: false,
        distance_diffuse_threshold: 1.0,
        distance_diffuse_curve: 1.0,
        preferred_evaluation_mode: PreferredEvaluationMode::PrecomputedCartesian,
        initial_evaluation_mode: LiveEvaluationMode::PrecomputedCartesian,
        cartesian_default_x_size: 21,
        cartesian_default_y_size: 21,
        cartesian_default_z_size: 9,
        cartesian_default_z_neg_size: 9,
    }
}

/// A dome of `speakers` loudspeakers named `S0`, `S1`, …: five rings, at ear
/// level (two fifths of them), 25°, 50° and 75° up, and 25° below, every
/// other ring turned by half a step. Any width from 15 up: a large
/// installation's layout rather than a home one's, for the tests of what a
/// wide layout costs and whether every loudspeaker of it is reached.
pub fn dome_layout(speakers: usize) -> SpeakerLayout {
    SpeakerLayout::from_speakers(
        (0..speakers)
            .map(|speaker| {
                let (azimuth, elevation) = dome_direction(speaker, speakers);
                Speaker::new(format!("S{speaker}"), azimuth, elevation)
            })
            .collect(),
    )
    .expect("dome layout")
}

/// Where loudspeaker `speaker` of [`dome_layout`]`(speakers)` is:
/// `(azimuth, elevation)` in degrees.
pub fn dome_direction(speaker: usize, speakers: usize) -> (f32, f32) {
    /// Elevation of each ring and its share of the loudspeakers, in percent;
    /// the ear-level ring also takes what the rounding leaves.
    const RINGS: [(f32, usize); 5] = [(0.0, 40), (25.0, 25), (50.0, 15), (75.0, 6), (-25.0, 14)];
    assert!(speakers >= 15, "a dome needs three loudspeakers per ring");
    let mut counts = RINGS.map(|(_, share)| (speakers * share / 100).max(3));
    counts[0] += speakers - counts.iter().sum::<usize>();
    let mut first = 0;
    for (ring, ((elevation, _), count)) in RINGS.into_iter().zip(counts).enumerate() {
        if speaker < first + count {
            let step = (speaker - first) as f32 + if ring % 2 == 1 { 0.5 } else { 0.0 };
            return (-180.0 + 360.0 * step / count as f32, elevation);
        }
        first += count;
    }
    unreachable!("speaker {speaker} of a dome of {speakers}")
}

/// [`spec`] with a 5 × 5 × 3 (+ 3) table and a unit room, for tests about
/// control state rather than gains: the table build stays trivial.
pub fn small_grid_spec(speaker_layout: SpeakerLayout) -> RendererSpec {
    RendererSpec {
        table_mode: VbapTableMode::Cartesian {
            x_size: 5,
            y_size: 5,
            z_size: 3,
            z_neg_size: 3,
        },
        room_ratio: [1.0, 1.0, 1.0],
        room_ratio_rear: 1.0,
        room_ratio_lower: 1.0,
        cartesian_default_x_size: 5,
        cartesian_default_y_size: 5,
        cartesian_default_z_size: 3,
        cartesian_default_z_neg_size: 3,
        ..spec(speaker_layout)
    }
}

/// A real [`RendererControl`] on 7.1.4 built from [`small_grid_spec`]: the
/// only way live options exist at runtime.
pub fn fixture_control() -> Arc<RendererControl> {
    let layout = SpeakerLayout::preset("7.1.4").expect("7.1.4 preset");
    SpatialRenderer::new(small_grid_spec(layout))
        .expect("fixture renderer")
        .renderer_control()
}

/// A scratch directory under the system temp directory, removed with all its
/// content when the value is dropped: a test that takes its files from one
/// leaves nothing behind, whether it passes or panics.
///
/// The directory is `<name>-<pid>-<n>`, created by this guard and so empty.
/// `n` comes from a counter shared by the whole process and is never handed
/// out twice, so no guard takes a path another one is removing: on Windows a
/// directory whose removal has not completed refuses a new one of its name
/// with "access denied", not "already exists". A directory that is already
/// there, left by an earlier process of the same id, is never reused nor
/// emptied. It dereferences to its path: `dir.join("config.yaml")`.
pub struct TempDir(std::path::PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self::create_in(&std::env::temp_dir(), name, &NEXT)
    }

    /// Only a name that is taken is passed over, and each is tried once. Any
    /// other error is a temp directory that cannot be used, and panics; so
    /// does an implausible run of taken names, rather than go on for ever.
    fn create_in(parent: &std::path::Path, name: &str, next: &AtomicU64) -> Self {
        const ATTEMPTS: usize = 1000;
        let pid = std::process::id();
        for _ in 0..ATTEMPTS {
            let n = next.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("{name}-{pid}-{n}"));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create scratch directory {}: {e}", path.display()),
            }
        }
        panic!(
            "create scratch directory {name}-{pid}-* in {}: {ATTEMPTS} names in a row are taken",
            parent.display()
        );
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{AtomicU64, TempDir};

    #[test]
    fn a_temp_dir_is_removed_when_its_test_passes_or_panics() {
        let dir = TempDir::new("orender-test-support-temp-dir");
        let path = dir.to_path_buf();
        std::fs::write(dir.join("file"), b"x").unwrap();
        drop(dir);
        assert!(!path.exists());

        let in_panic = std::sync::Mutex::new(None);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dir = TempDir::new("orender-test-support-temp-dir");
            *in_panic.lock().unwrap() = Some(dir.to_path_buf());
            std::fs::create_dir_all(dir.join("nested")).unwrap();
            panic!("a failing test");
        }));
        assert!(panicked.is_err());
        let path = in_panic
            .lock()
            .unwrap()
            .take()
            .expect("the guard was created");
        assert!(!path.exists());
    }

    /// A directory an earlier process of the same id left sits where the
    /// guard would go: the guard takes an empty directory of its own and
    /// leaves that one alone.
    #[test]
    fn a_temp_dir_never_takes_over_a_directory_that_is_already_there() {
        let parent = TempDir::new("orender-test-support-leftover");
        let leftover = parent.join(format!("same-{}-0", std::process::id()));
        std::fs::create_dir(&leftover).unwrap();
        std::fs::write(leftover.join("config.yaml"), b"previous run").unwrap();

        let dir = TempDir::create_in(&parent, "same", &AtomicU64::new(0));
        assert_ne!(dir.path(), leftover);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let path = dir.to_path_buf();
        drop(dir);
        assert!(!path.exists());
        assert_eq!(
            std::fs::read(leftover.join("config.yaml")).unwrap(),
            b"previous run"
        );
    }

    /// Threads that create and drop guards of one name never get a path a
    /// guard of this process has already had, even once it is removed.
    #[test]
    fn concurrent_temp_dirs_of_one_name_never_share_a_path() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 50;
        let mut paths: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        (0..ROUNDS)
                            .map(|_| {
                                let dir = TempDir::new("orender-test-support-concurrent");
                                std::fs::write(dir.join("file"), b"x").unwrap();
                                dir.to_path_buf()
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads
                .into_iter()
                .flat_map(|thread| thread.join().unwrap())
                .collect()
        });
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), THREADS * ROUNDS);
    }

    /// A temp directory nothing can be created in fails at the first attempt
    /// and names the path.
    #[test]
    fn a_temp_dir_that_cannot_be_created_fails_at_once() {
        let parent = TempDir::new("orender-test-support-unusable");
        let missing = parent.join("missing");
        let next = AtomicU64::new(0);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            TempDir::create_in(&missing, "same", &next)
        }));
        let message = *panicked
            .err()
            .expect("a directory was created in a missing one")
            .downcast::<String>()
            .unwrap();
        assert!(message.contains(&*missing.to_string_lossy()), "{message}");
        assert_eq!(next.into_inner(), 1);
    }
}
