//! Live head-tracking input (e.g. SensorsOSC on Android).
//!
//! The orientation arrives on an arbitrary OSC address as a few floats. This
//! module owns the *pure* parts — value-format decoding, recenter reference and
//! exponential smoothing — so they are unit-testable without any OSC plumbing.
//! The transport glue (address match, locking) lives in the engine's OSC loop.

use std::sync::Arc;

use super::HeadPose;

/// How to interpret the float payload of a head-tracking OSC message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeadTrackingFormat {
    /// Best-effort: 4 floats → `[x, y, z, w]` quaternion (Android order);
    /// 3 floats → rotation vector (`[x, y, z]`, `w` derived).
    #[default]
    Auto,
    /// Explicit quaternion `[x, y, z, w]`.
    Quat,
    /// Rotation vector `[x, y, z]`; `w = √(1 − x² − y² − z²)`.
    RotVec,
    /// Euler degrees `[yaw, pitch, roll]`.
    Euler,
}

impl HeadTrackingFormat {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "quat" | "quaternion" => Some(Self::Quat),
            "rotvec" | "rotation_vector" | "rotationvector" => Some(Self::RotVec),
            "euler" | "orientation" | "ypr" => Some(Self::Euler),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Quat => "quat",
            Self::RotVec => "rotvec",
            Self::Euler => "euler",
        }
    }

    /// Decode a raw orientation from the message's float arguments. `None`
    /// for a payload that is no orientation: too few values, one that is not
    /// finite, or a quaternion with no direction (zero, or too large to
    /// measure). Such a payload is not a sample of the sensor: it must not
    /// be taken for the identity, which is one.
    pub fn parse(self, args: &[f32]) -> Option<HeadPose> {
        match self {
            Self::Quat => quat_pose(first4(args)?),
            Self::RotVec => rotvec_pose(first3(args)?),
            Self::Euler => {
                let [yaw, pitch, roll] = finite(first3(args)?)?;
                Some(HeadPose::from_euler_deg(yaw, pitch, roll))
            }
            Self::Auto => {
                if args.len() >= 4 {
                    quat_pose(first4(args)?)
                } else {
                    rotvec_pose(first3(args)?)
                }
            }
        }
    }
}

/// The values, if every one is a finite number.
fn finite<const N: usize>(values: [f32; N]) -> Option<[f32; N]> {
    values.iter().all(|v| v.is_finite()).then_some(values)
}

/// An `[x, y, z, w]` quaternion as a pose, if it has a direction.
fn quat_pose(values: [f32; 4]) -> Option<HeadPose> {
    let [x, y, z, w] = finite(values)?;
    let norm = (w * w + x * x + y * y + z * z).sqrt();
    (norm.is_finite() && norm >= MIN_QUAT_NORM).then(|| HeadPose::from_quat(w, x, y, z))
}

/// A rotation vector as a pose. All zeros is a genuine one: no rotation.
fn rotvec_pose(values: [f32; 3]) -> Option<HeadPose> {
    let [x, y, z] = finite(values)?;
    // The vector part of a unit quaternion is no longer than one: a longer
    // one (rounding aside) is some other reading, not a rotation, and one
    // too large to measure is not a number at all.
    let length_sq = x * x + y * y + z * z;
    (length_sq <= MAX_ROTVEC_LENGTH_SQ).then(|| rotvec_to_pose(x, y, z))
}

/// Longest rotation vector taken for one, squared: one, and the rounding of
/// a sender that transmits a half turn in single precision.
const MAX_ROTVEC_LENGTH_SQ: f32 = 1.0 + 1e-3;

/// Shortest quaternion taken for an orientation. Senders give unit ones;
/// this only tells a rounded one from an empty payload.
const MIN_QUAT_NORM: f32 = 1e-3;

fn first3(a: &[f32]) -> Option<[f32; 3]> {
    match a {
        [x, y, z, ..] => Some([*x, *y, *z]),
        _ => None,
    }
}

fn first4(a: &[f32]) -> Option<[f32; 4]> {
    match a {
        [x, y, z, w, ..] => Some([*x, *y, *z, *w]),
        _ => None,
    }
}

/// Android rotation-vector → quaternion: the three components are the vector part
/// `(x, y, z)`; the scalar `w` is recovered (clamped) from unit-norm.
fn rotvec_to_pose(x: f32, y: f32, z: f32) -> HeadPose {
    let w = (1.0 - (x * x + y * y + z * z)).max(0.0).sqrt();
    HeadPose::from_quat(w, x, y, z)
}

/// Where head orientations come from.
///
/// `Osc` is the original input: any program sending OSC to the configured
/// address. The other sources are tracker hardware read by the separate
/// `omniphony-tracker` helper executable, which the engine is to launch and
/// supervise itself (the Bluetooth / vendor plumbing stays out of the
/// engine's address space; that part is not in this revision, where a
/// helper source receives no pose). While a helper source is selected, OSC poses on
/// the configured address are ignored, so two sources never fight; the
/// address and format stay as the user set them for when `Osc` comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeadTrackingSource {
    /// OSC on `address`, decoded per `format`. Nothing is spawned.
    #[default]
    Osc,
    /// Waves Nx Head Tracker (Bluetooth LE), through the helper.
    Nx,
    /// Sony's Head Tracker app (Windows / macOS) over its local UDP port,
    /// through the helper.
    Sony,
}

/// Default UDP port of the Sony Head Tracker app.
pub const DEFAULT_SONY_PORT: u16 = 4243;

impl HeadTrackingSource {
    pub const ALL: [&'static str; 3] = ["osc", "nx", "sony"];
    pub const COUNT: usize = Self::ALL.len();
    /// Every source, in the order of [`index`](Self::index).
    pub const EACH: [Self; Self::COUNT] = [Self::Osc, Self::Nx, Self::Sony];

    /// Where this source's per-sensor state is kept
    /// ([`HeadTracking::frames`]).
    pub fn index(self) -> usize {
        match self {
            Self::Osc => 0,
            Self::Nx => 1,
            Self::Sony => 2,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "osc" => Some(Self::Osc),
            "nx" => Some(Self::Nx),
            "sony" => Some(Self::Sony),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Osc => "osc",
            Self::Nx => "nx",
            Self::Sony => "sony",
        }
    }

    /// Whether this source is read by the helper executable.
    pub fn uses_helper(self) -> bool {
        self != Self::Osc
    }
}

/// What the tracker helper is doing, as published to clients
/// (`binaural.tracking.helper.state`). The helper reports the states from
/// `Starting` to `Error` itself; `Off` and `Missing` are the engine's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HelperState {
    /// No helper runs (OSC source, or tracking not in use).
    #[default]
    Off,
    /// The helper executable was not found.
    Missing,
    Starting,
    Scanning,
    Connecting,
    Waiting,
    Receiving,
    Stale,
    Error,
}

impl HelperState {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "off" => Self::Off,
            "missing" => Self::Missing,
            "starting" => Self::Starting,
            "scanning" => Self::Scanning,
            "connecting" => Self::Connecting,
            "waiting" => Self::Waiting,
            "receiving" => Self::Receiving,
            "stale" => Self::Stale,
            "error" => Self::Error,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Missing => "missing",
            Self::Starting => "starting",
            Self::Scanning => "scanning",
            Self::Connecting => "connecting",
            Self::Waiting => "waiting",
            Self::Receiving => "receiving",
            Self::Stale => "stale",
            Self::Error => "error",
        }
    }
}

/// The tracker helper's last reported status (see [`HelperState`]), kept on
/// `RendererControl` and published in the state snapshot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HeadTrackerStatus {
    pub state: HelperState,
    /// Device name, when the helper knows it.
    pub device: Option<String>,
    /// Battery level as the helper reports it (percent), when known.
    pub battery: Option<f32>,
    /// Human-readable detail: what failed, what is awaited.
    pub message: Option<String>,
}

impl HeadTrackerStatus {
    /// A status the engine sets itself, with an optional message.
    pub fn engine(state: HelperState, message: Option<String>) -> Self {
        Self {
            state,
            device: None,
            battery: None,
            message,
        }
    }
}

/// Which tracker helper to run: the head-tracking options it depends on.
/// What the engine's supervisor starts, and what a published status is
/// about ([`HeadTrackerReport`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperSpec {
    /// A helper source (never [`HeadTrackingSource::Osc`]).
    pub source: HeadTrackingSource,
    /// The Sony app's port; 0 for the other sources, so changing it does
    /// not restart a helper that does not use it.
    pub sony_port: u16,
}

impl HelperSpec {
    /// The spec the options call for, `None` for the OSC source.
    pub fn from_tracking(tracking: &HeadTracking) -> Option<Self> {
        tracking.source.uses_helper().then(|| Self {
            source: tracking.source,
            sony_port: Self::port_for(tracking),
        })
    }

    /// Whether `tracking` calls for this very spec (no allocation).
    pub fn matches(&self, tracking: &HeadTracking) -> bool {
        self.source == tracking.source && self.sony_port == Self::port_for(tracking)
    }

    /// The port a helper for `tracking` is given: the Sony port for the
    /// Sony source, 0 otherwise.
    pub fn port_for(tracking: &HeadTracking) -> u16 {
        if tracking.source == HeadTrackingSource::Sony {
            tracking.sony_port
        } else {
            0
        }
    }
}

/// The helper's status as kept on `RendererControl`, with the helper it is
/// about: a status outlives the options it was reported for (a paused player
/// renders no frame, so the helper keeps running after an option change),
/// and a client must not be shown one helper's status under another's
/// options ([`shown_for`](Self::shown_for)).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HeadTrackerReport {
    pub status: HeadTrackerStatus,
    /// The helper `status` is about; `None` for one about no helper in
    /// particular (`off`, the engine failing to start its thread).
    pub about: Option<HelperSpec>,
    /// Which selection of a helper the options called for when the status
    /// was recorded ([`HeadTracking::helper_selection`]). The same source
    /// and port chosen again after another choice is another selection: what
    /// was recorded under the first one (a device, a battery level, a state)
    /// is not shown for it, until a status is recorded again.
    pub selection: u64,
}

impl HeadTrackerReport {
    /// The status to show while the options are `tracking` with the binaural
    /// output on (`binaural`): `off` unless they call for a helper and the
    /// status is about that very helper, recorded under the selection in
    /// force (or about none in particular).
    pub fn shown_for(&self, tracking: &HeadTracking, binaural: bool) -> Option<&HeadTrackerStatus> {
        let wanted = binaural
            && tracking.source.uses_helper()
            && self.about.as_ref().is_none_or(|spec| {
                spec.matches(tracking) && self.selection == tracking.helper_selection
            });
        wanted.then_some(&self.status)
    }
}

impl std::ops::Deref for HeadTrackerReport {
    type Target = HeadTrackerStatus;
    fn deref(&self) -> &HeadTrackerStatus {
        &self.status
    }
}

/// Head-tracking configuration *and* live recenter/smoothing state. Written by
/// the OSC listener thread; the smoothed result is mirrored into
/// `BinauralLiveParams::head_pose`, which the render thread reads.
#[derive(Debug, Clone)]
pub struct HeadTracking {
    /// Where poses come from (see [`HeadTrackingSource`]).
    pub source: HeadTrackingSource,
    /// The config last read or saved holds, as its source, a value this
    /// build does not know (a newer build's), read as the default. A fact
    /// about that file, not about the live state: it is what makes a choice
    /// of the source a change to save even where the live source reads the
    /// same ([`replaces_stored_source`](Self::replaces_stored_source)).
    pub stored_source_unknown: bool,
    /// A source was chosen and not saved yet: every source set (over OSC,
    /// or on the command line), the live one sent again included. A save
    /// writes the live source only then; otherwise it leaves a source this
    /// build does not know in the file, also one written there while the
    /// engine runs. Handed over to the next engine instance with the
    /// unsaved state, and spent by the Save that writes it.
    pub source_chosen: bool,
    /// Counts the choices ([`source_chosen`](Self::source_chosen)), so that
    /// a Save takes back the one it wrote and no later one.
    pub source_choices: u32,
    /// UDP port of the Sony Head Tracker app (the `sony` source).
    pub sony_port: u16,
    /// OSC address carrying the orientation. `None`/empty → tracking disabled.
    /// Shared, so that a copy of the params (the render thread's own rare
    /// writes make one) neither copies nor compares the text.
    pub address: Option<Arc<str>>,
    /// The address whose sensor the OSC frames belong to while `address` is
    /// off (the config's `osc_sensor`, or the last address left with a
    /// frame other than neutral), so that what this state writes into a
    /// config (a Save, a handoff, a new profile) names that sensor, and its
    /// frames go with it. Kept while another address is tried, so that
    /// turning tracking off finds it again, after a handoff or a restart
    /// too.
    pub osc_sensor: Option<Arc<str>>,
    /// Value format of the payload.
    pub format: HeadTrackingFormat,
    /// Exponential smoothing in [0, 1): 0 = instant, higher = smoother/laggier.
    pub smoothing: f32,
    /// Flip the applied rotation, for sensors whose motion comes out mirrored.
    pub invert: bool,
    /// The recenter reference and the axis calibration of each sensor
    /// captured from or read from the config ([`KnownFrames`]), by the
    /// sensor's identity ([`SensorId`]: the source, and the OSC address or
    /// the Sony port that tells its sensors apart). They describe how one
    /// sensor sits on the head: the sensor in use reads its own
    /// ([`frame`](Self::frame)), a sensor never captured from starts
    /// neutral, and selecting another one, or none (tracking off), neither
    /// applies a frame to it nor loses one.
    pub frames: KnownFrames,
    /// The sensor that supplied the last capture (a recenter, a calibration
    /// step or reset): the one whose frame the immediate write of that
    /// capture stores, and only into a config that names that very sensor,
    /// whatever is selected by the time the write runs.
    pub captured: Option<SensorId>,
    /// Last raw orientation received from the stream in use (captured as the
    /// reference on recenter); `None` until it sends one
    /// ([`forget_samples`](Self::forget_samples)).
    pub last_raw: Option<HeadPose>,
    /// The head pose in use is a stream's: [`ingest`](Self::ingest) sets
    /// it, a pose set by hand clears it ([`set_manual_pose`]), whatever its
    /// value, and so does a change of sensor, which retires the pose
    /// (`live_params::note_tracking_writes`). Kept when a stream merely
    /// stops (a helper session ending): the pose it left is still its own.
    ///
    /// [`set_manual_pose`]: crate::live_params::BinauralLiveParams::set_manual_pose
    pub pose_from_stream: bool,
    /// A pose arrived from the helper selected, under the selection in
    /// force (`live_params::note_tracking_writes` clears it when another
    /// helper is called for). Until then a helper source tracks nothing:
    /// see [`tracks_listener`](Self::tracks_listener).
    pub helper_fed: bool,
    /// Arrival time of the last packet, for the time-based smoothing step.
    /// `None` until the first packet.
    pub last_packet: Option<std::time::Instant>,
    /// Poses captured so far by an in-progress calibration.
    pub calibration: Calibration,
    /// Bumped by every published write of the live params that changes an
    /// option the tracker helper depends on (the source, the Sony port, the
    /// output mode): see
    /// `live_params::note_tracking_writes`. Writers never set it; the
    /// live cell does, from the value the write started from, so it only
    /// ever grows. The render thread compares this one integer per frame
    /// instead of the options themselves, and the
    /// engine's supervisor records the revision it applied, so a later edit
    /// that returns to an earlier value is still a change.
    pub helper_revision: u64,
    /// Counts the changes of the helper the options call for: its source,
    /// the port it reads, and whether one is wanted at all (a helper source
    /// with the binaural output). Kept by the live cell like the revision.
    /// A status is recorded under one selection
    /// ([`HeadTrackerReport::selection`]), so what a helper reported is not
    /// shown again when the same choice comes back after another.
    pub helper_selection: u64,
    /// The oldest tracker-helper session whose poses are still taken
    /// ([`end_helper_sessions`](Self::end_helper_sessions)). Never lowered:
    /// the live cell keeps the highest across a reload of the params.
    pub helper_session: u64,
}

/// How one sensor sits on the head, as captured from its own poses.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SensorFrame {
    /// Orientation captured at the last recenter — defines "looking forward".
    pub reference: HeadPose,
    /// Sensor-to-head axis calibration: the rotation taking a vector's
    /// coordinates in the sensor's frame to the head's (right, front, up).
    /// Identity until calibrated — the sensor's axes are then assumed to be
    /// the head's, which is only true for one way of strapping it on.
    pub axes: HeadPose,
}

/// Which sensor poses come from: the source, and what tells its sensors
/// apart. Two OSC addresses are two sensors, and so are two Sony ports;
/// the Nx source reads one.
#[derive(Debug, Clone)]
pub struct SensorId {
    pub source: HeadTrackingSource,
    key: SensorKey,
}

#[derive(Debug, Clone)]
enum SensorKey {
    /// The OSC address, trimmed when compared.
    Address(Arc<str>),
    Port(u16),
    Device,
}

impl PartialEq for SensorId {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && match (&self.key, &other.key) {
                (SensorKey::Address(a), SensorKey::Address(b)) => {
                    Arc::ptr_eq(a, b) || a.trim() == b.trim()
                }
                (SensorKey::Port(a), SensorKey::Port(b)) => a == b,
                (SensorKey::Device, SensorKey::Device) => true,
                _ => false,
            }
    }
}

impl SensorId {
    /// The sensor of `source` under these settings: `None` for the OSC
    /// source without an address (no sensor at all).
    pub fn of(source: HeadTrackingSource, address: Option<&str>, sony_port: u16) -> Option<Self> {
        let key = match source {
            HeadTrackingSource::Osc => {
                let address = address.map(str::trim).filter(|a| !a.is_empty())?;
                SensorKey::Address(address.into())
            }
            HeadTrackingSource::Sony => SensorKey::Port(sony_port),
            HeadTrackingSource::Nx => SensorKey::Device,
        };
        Some(Self { source, key })
    }

    /// The OSC address that tells this sensor apart, if it is an OSC one.
    pub fn address(&self) -> Option<&str> {
        match &self.key {
            SensorKey::Address(address) => Some(address.trim()),
            _ => None,
        }
    }

    /// [`of`](Self::of) sharing the live address instead of copying it.
    fn of_live(
        source: HeadTrackingSource,
        address: &Option<Arc<str>>,
        sony_port: u16,
    ) -> Option<Self> {
        let key = match source {
            HeadTrackingSource::Osc => {
                let address = address.as_ref().filter(|a| !a.trim().is_empty())?;
                SensorKey::Address(Arc::clone(address))
            }
            HeadTrackingSource::Sony => SensorKey::Port(sony_port),
            HeadTrackingSource::Nx => SensorKey::Device,
        };
        Some(Self { source, key })
    }
}

/// The frames of the sensors captured from or read from the config, by
/// sensor ([`HeadTracking::frames`]). Shared on copy: a write of the live
/// params clones them whole, the render thread's rare ones included, and a
/// clone must not allocate; a capture or a read copies the list on write.
/// Bounded: past [`KnownFrames::MAX`] sensors with a frame learnt (not
/// neutral) a new one is refused, and every frame learnt stays (a capture
/// reports the refusal). A neutral frame is kept too, so that a Save writes
/// it over what the file holds (the running config's sensors), but under
/// its own bound, [`MAX_NEUTRAL`](KnownFrames::MAX_NEUTRAL): as many for
/// the user's captures, plus one per source for the sensors seeded neutral
/// at boot, so that neither takes room from the user's captures.
#[derive(Debug, Clone, Default)]
pub struct KnownFrames(Arc<Vec<(SensorId, SensorFrame)>>);

impl KnownFrames {
    /// Sensors kept with a frame learnt; one per OSC address and Sony port
    /// calibrated in a session.
    pub const MAX: usize = 16;
    /// Sensors kept neutral: as many captured neutral (a sensor already
    /// aligned with the head), plus the one each source seeds at boot.
    pub const MAX_NEUTRAL: usize = Self::MAX + HeadTrackingSource::COUNT;

    /// The frame of `sensor`, if one was captured or read.
    pub fn get(&self, sensor: &SensorId) -> Option<SensorFrame> {
        self.0.iter().find(|(id, _)| id == sensor).map(|(_, f)| *f)
    }

    /// Record `frame` as `sensor`'s. `false`, and nothing changed, when
    /// that would keep more than [`MAX`](Self::MAX) frames learnt, or more
    /// than [`MAX_NEUTRAL`](Self::MAX_NEUTRAL) neutral ones.
    pub fn set(&mut self, sensor: SensorId, frame: SensorFrame) -> bool {
        let neutral = frame == SensorFrame::default();
        let at = self.0.iter().position(|(id, _)| *id == sensor);
        let same_kind = at.is_some_and(|at| (self.0[at].1 == SensorFrame::default()) == neutral);
        if !same_kind {
            let alike = self
                .0
                .iter()
                .filter(|(_, f)| (*f == SensorFrame::default()) == neutral)
                .count();
            let bound = if neutral {
                Self::MAX_NEUTRAL
            } else {
                Self::MAX
            };
            if alike >= bound {
                return false;
            }
        }
        match at {
            Some(at) => Arc::make_mut(&mut self.0)[at].1 = frame,
            None => Arc::make_mut(&mut self.0).push((sensor, frame)),
        }
        true
    }

    /// Every sensor known, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &(SensorId, SensorFrame)> {
        self.0.iter()
    }
}

/// The three poses of an axis calibration, captured in order: looking
/// ahead (which also recenters), then with the head turned to the **left**,
/// then looking **up**. The turn gives the head's up axis in sensor
/// coordinates, the nod its right axis; front is their cross product. Three
/// poses because a turn alone cannot tell which horizontal direction is
/// ahead, and no assumption about how the sensor is mounted is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationStep {
    Front,
    Left,
    Up,
    /// Forget the calibration: sensor axes = head axes again.
    Reset,
}

impl CalibrationStep {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "front" | "ahead" | "forward" => Some(Self::Front),
            "left" => Some(Self::Left),
            "up" => Some(Self::Up),
            "reset" | "clear" => Some(Self::Reset),
            _ => None,
        }
    }
}

/// In-progress calibration poses.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Calibration {
    /// Raw orientation captured looking ahead.
    pub front: Option<HeadPose>,
    /// Raw orientation captured with the head turned left.
    pub left: Option<HeadPose>,
}

impl Calibration {
    /// 0 = nothing captured (idle), 1 = front captured (turn left next),
    /// 2 = left captured (look up next).
    pub fn step(&self) -> u8 {
        match (self.front, self.left) {
            (None, _) => 0,
            (Some(_), None) => 1,
            (Some(_), Some(_)) => 2,
        }
    }
}

impl Default for HeadTracking {
    fn default() -> Self {
        Self {
            source: HeadTrackingSource::Osc,
            stored_source_unknown: false,
            source_chosen: false,
            source_choices: 0,
            sony_port: DEFAULT_SONY_PORT,
            address: None,
            osc_sensor: None,
            format: HeadTrackingFormat::Auto,
            smoothing: 0.2,
            invert: false,
            frames: KnownFrames::default(),
            captured: None,
            last_raw: None,
            pose_from_stream: false,
            helper_fed: false,
            last_packet: None,
            calibration: Calibration::default(),
            helper_revision: 0,
            helper_selection: 0,
            helper_session: 0,
        }
    }
}

/// Packet rate the `smoothing` setting is defined at: the value keeps the
/// meaning it always had for a 30 Hz source (Sensors2OSC), and other rates
/// get the same time constant instead of the same per-packet step.
pub const SMOOTHING_REFERENCE_HZ: f32 = 30.0;

/// Longest interval a single step may account for. A source that paused
/// (app in the background, Bluetooth drop) then resumes should converge on
/// its first packets, not teleport to the target in one.
const MAX_STEP_S: f32 = 0.25;

/// Whether two addresses are the same: at once for one carried from a copy of
/// the params to the next, by their text only where one was written.
fn same_address(a: &Option<Arc<str>>, b: &Option<Arc<str>>) -> bool {
    match (a, b) {
        // Spaces aside, as a sensor's address is compared (`SensorId`).
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.trim() == b.trim(),
        (None, None) => true,
        _ => false,
    }
}

/// Why a capture is refused before the first sample.
const NO_SAMPLE: &str = "the head tracker has not sent a pose yet";

/// Why a capture is refused with no sensor in use (the OSC source without
/// an address). No sample is kept then, so [`NO_SAMPLE`] comes first.
const NO_SENSOR: &str = "no head tracker is in use";
const FRAMES_FULL: &str =
    "too many head-tracking sensors recorded in this session; restart to capture from another";

impl HeadTracking {
    /// Whether the next Save replaces the stored source with the live one
    /// where the file holds a value this build does not know: a source was
    /// chosen since the last Save.
    pub fn replaces_stored_source(&self) -> bool {
        self.source_chosen && self.stored_source_unknown
    }

    /// The sensor in use: `None` for the OSC source without an address.
    pub fn sensor(&self) -> Option<SensorId> {
        self.sensor_of(self.source)
    }

    /// The sensor `source` reads under these settings (its OSC address,
    /// its Sony port), selected or not.
    pub fn sensor_of(&self, source: HeadTrackingSource) -> Option<SensorId> {
        SensorId::of_live(source, &self.address, self.sony_port)
    }

    /// The frame of the sensor in use; neutral for a sensor never captured
    /// from, and for none.
    pub fn frame(&self) -> SensorFrame {
        self.sensor()
            .and_then(|sensor| self.frames.get(&sensor))
            .unwrap_or_default()
    }

    /// The frame of the sensor `source` reads under these settings,
    /// selected or not; neutral where none is known.
    pub fn frame_of(&self, source: HeadTrackingSource) -> SensorFrame {
        self.sensor_of(source)
            .and_then(|sensor| self.frames.get(&sensor))
            .unwrap_or_default()
    }

    /// The recenter reference of the sensor in use.
    pub fn reference(&self) -> HeadPose {
        self.frame().reference
    }

    /// The axis calibration of the sensor in use.
    pub fn axes(&self) -> HeadPose {
        self.frame().axes
    }

    /// Change the frame of the sensor in use, and record it as the one
    /// captured from ([`captured`](Self::captured)). `None`, and nothing
    /// changed, when no sensor is in use. What [`recenter`](Self::recenter)
    /// and [`calibrate`](Self::calibrate) do with a sample.
    pub fn capture(&mut self, change: impl FnOnce(&mut SensorFrame)) -> Result<(), &'static str> {
        let sensor = self.sensor().ok_or(NO_SENSOR)?;
        let known = self.frames.get(&sensor);
        let mut frame = known.unwrap_or_default();
        change(&mut frame);
        // Kept like any other, neutral included, so that it is written over
        // what a file holds for the sensor. No room for it: the capture is
        // refused before anything changes.
        if !self.frames.set(sensor.clone(), frame) {
            return Err(FRAMES_FULL);
        }
        self.captured = Some(sensor);
        Ok(())
    }

    /// Whether `addr` is the configured tracking address (non-empty match).
    pub fn matches(&self, addr: &str) -> bool {
        self.address
            .as_deref()
            .is_some_and(|a| !a.is_empty() && a == addr)
    }

    /// Whether an OSC message on `addr` is a pose to ingest: the configured
    /// address, while the OSC source is selected. A helper source owns the
    /// pose alone, so a stray OSC feed cannot fight it.
    pub fn accepts_osc(&self, addr: &str) -> bool {
        self.source == HeadTrackingSource::Osc && self.matches(addr)
    }

    /// Whether the listener is tracked at all: an OSC address is configured
    /// for the OSC source, or a helper source is selected.
    pub fn in_use(&self) -> bool {
        match self.source {
            HeadTrackingSource::Osc => self
                .address
                .as_deref()
                .is_some_and(|a| !a.trim().is_empty()),
            _ => true,
        }
    }

    /// Whether the costly per-orientation data (the BRIR set) is kept for
    /// a head that turns: an OSC address configured, or a helper source
    /// whose helper has sent a pose. A helper source merely selected calls
    /// for nothing of its own, since nothing may ever answer (no tracker,
    /// no helper), and changes nothing either: it keeps what the OSC
    /// address calls for, so that choosing a source reloads no set until a
    /// helper actually feeds poses.
    pub fn tracks_listener(&self) -> bool {
        let osc = self
            .address
            .as_deref()
            .is_some_and(|a| !a.trim().is_empty());
        match self.source {
            HeadTrackingSource::Osc => osc,
            _ => self.helper_fed || osc,
        }
    }

    /// Whether the poses `other` calls for come from the same sensor: the
    /// same stream, however its poses are decoded. Another format reads the
    /// same head another way; the pose in use is still that head's.
    pub fn same_sensor(&self, other: &Self) -> bool {
        self.source == other.source
            && match self.source {
                HeadTrackingSource::Osc => same_address(&self.address, &other.address),
                HeadTrackingSource::Sony => self.sony_port == other.sony_port,
                HeadTrackingSource::Nx => true,
            }
    }

    /// Whether the poses `other` calls for come from the same stream, read
    /// the same way: the source, and the options it reads its poses by.
    pub fn same_stream(&self, other: &Self) -> bool {
        self.source == other.source
            && match self.source {
                HeadTrackingSource::Osc => {
                    same_address(&self.address, &other.address) && self.format == other.format
                }
                HeadTrackingSource::Sony => self.sony_port == other.sony_port,
                HeadTrackingSource::Nx => true,
            }
    }

    /// Forget what the stream in use sent: the last sample and the
    /// calibration in progress. Another sensor's poses are in another frame,
    /// so neither may be used with them. The live cell does this when a write
    /// changes the stream (`live_params::note_tracking_writes`).
    pub fn forget_samples(&mut self) {
        self.last_raw = None;
        self.last_packet = None;
        self.calibration = Calibration::default();
    }

    /// The helper sessions before `session` are over: their poses are refused
    /// from now on, and what a helper source left here is forgotten. Sessions
    /// are numbered in the order they start (one helper process following
    /// one device), so a late call for an older one does nothing.
    pub fn end_helper_sessions(&mut self, session: u64) {
        if session <= self.helper_session {
            return;
        }
        self.helper_session = session;
        if self.source.uses_helper() {
            self.forget_samples();
        }
    }

    /// Convert a raw device orientation, relative to the recenter reference, into
    /// the world→head rotation the renderer applies to source positions. At the
    /// instant of recenter (`raw == reference`) this is the identity.
    fn world_to_head(&self, raw: HeadPose) -> HeadPose {
        // The relative rotation since the recenter, in the sensor's frame…
        let SensorFrame { reference, axes } = self.frame();
        let rel = if self.invert {
            reference.conjugate().mul(raw)
        } else {
            raw.conjugate().mul(reference)
        };
        // …expressed in the head's frame through the axis calibration
        // (a similarity: identity axes leave it untouched).
        axes.mul(rel).mul(axes.conjugate()).normalized()
    }

    /// Advance the axis calibration with the current raw orientation.
    /// Returns `Ok(true)` when the calibration just completed (the axes were
    /// updated), `Ok(false)` when a pose was captured or the calibration
    /// reset, `Err` with the reason when the step is out of order or the
    /// captured poses do not describe a turn / a nod.
    pub fn calibrate(&mut self, step: CalibrationStep) -> Result<bool, String> {
        if step == CalibrationStep::Reset {
            self.capture(|frame| frame.axes = HeadPose::identity())?;
            self.calibration = Calibration::default();
            return Ok(false);
        }
        let raw = self.last_raw.ok_or(NO_SAMPLE)?;
        match step {
            CalibrationStep::Reset => unreachable!("handled above"),
            CalibrationStep::Front => {
                // Looking ahead is also the recenter.
                self.capture(|frame| frame.reference = raw)?;
                self.calibration = Calibration {
                    front: Some(raw),
                    left: None,
                };
                Ok(false)
            }
            CalibrationStep::Left => {
                let Some(front) = self.calibration.front else {
                    return Err("look ahead first (step 1) before turning left".into());
                };
                let turn = front.conjugate().mul(raw);
                if turn.axis().is_none() {
                    return Err("the head did not turn: no rotation between the two poses".into());
                }
                self.calibration.left = Some(raw);
                Ok(false)
            }
            CalibrationStep::Up => {
                let (Some(front), Some(left)) = (self.calibration.front, self.calibration.left)
                else {
                    return Err("look ahead, then turn left, before looking up".into());
                };
                // Rotation axes of the two moves, in sensor coordinates: the
                // turn's is the head's up, the nod's is the head's right.
                let up = front
                    .conjugate()
                    .mul(left)
                    .axis()
                    .ok_or_else(|| "the turn had no rotation".to_string())?;
                let nod = front.conjugate().mul(raw).axis().ok_or_else(|| {
                    "the head did not nod: no rotation between the poses".to_string()
                })?;
                // Orthonormalise: right ⟂ up, front = up × right.
                let dot = nod[0] * up[0] + nod[1] * up[1] + nod[2] * up[2];
                let mut right = [
                    nod[0] - dot * up[0],
                    nod[1] - dot * up[1],
                    nod[2] - dot * up[2],
                ];
                let n = (right[0] * right[0] + right[1] * right[1] + right[2] * right[2]).sqrt();
                if n < 0.2 {
                    return Err("the nod was along the turn's axis: look up, not sideways".into());
                }
                for v in right.iter_mut() {
                    *v /= n;
                }
                let front_axis = [
                    up[1] * right[2] - up[2] * right[1],
                    up[2] * right[0] - up[0] * right[2],
                    up[0] * right[1] - up[1] * right[0],
                ];
                self.capture(|frame| frame.axes = HeadPose::from_rows(right, front_axis, up))?;
                self.calibration = Calibration::default();
                Ok(true)
            }
        }
    }

    /// Ingest a raw orientation received at `now` and return the new smoothed
    /// pose to render with. `current` is the pose currently in use.
    ///
    /// The smoothing is exponential in **time**, not per packet: the step is
    /// `1 − exp(−Δt/τ)` with `τ` derived from `smoothing` at
    /// [`SMOOTHING_REFERENCE_HZ`], so a 100 Hz tracker and a 30 Hz one settle
    /// in the same milliseconds for the same setting. (Per packet, the same
    /// setting used to make the fast tracker three times as sluggish.)
    pub fn ingest(
        &mut self,
        raw: HeadPose,
        current: HeadPose,
        now: std::time::Instant,
    ) -> HeadPose {
        self.last_raw = Some(raw);
        self.helper_fed |= self.source.uses_helper();
        let target = self.world_to_head(raw);
        let dt = match self.last_packet.replace(now) {
            Some(prev) => now
                .saturating_duration_since(prev)
                .as_secs_f32()
                .min(MAX_STEP_S),
            // First packet: behave as one reference interval.
            None => 1.0 / SMOOTHING_REFERENCE_HZ,
        };
        self.pose_from_stream = true;
        current.nlerp(target, Self::step(self.smoothing, dt))
    }

    /// Fraction of the way to the target to move after `dt` seconds:
    /// `1 − smoothing` at the reference interval, exactly as before, and the
    /// same time constant elsewhere. `smoothing` 0 is instant.
    fn step(smoothing: f32, dt: f32) -> f32 {
        let s = smoothing.clamp(0.0, 0.999);
        if s <= 0.0 {
            return 1.0;
        }
        // τ = −1 / (f_ref · ln s), so that 1 − exp(−(1/f_ref)/τ) = 1 − s.
        let tau = -1.0 / (SMOOTHING_REFERENCE_HZ * s.ln());
        crate::dsp::iir::one_pole_smoothing(dt, tau).clamp(0.0, 1.0)
    }

    /// Capture the current raw orientation as the new "forward" reference.
    /// `Err` with the reason, and nothing changed, when the stream in use has
    /// sent none yet.
    pub fn recenter(&mut self) -> Result<(), &'static str> {
        let raw = self.last_raw.ok_or(NO_SAMPLE)?;
        self.capture(|frame| frame.reference = raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(p: HeadPose, q: HeadPose) {
        let d = (p.w - q.w).abs() + (p.x - q.x).abs() + (p.y - q.y).abs() + (p.z - q.z).abs();
        // q and −q are the same rotation; accept either sign.
        let d2 = (p.w + q.w).abs() + (p.x + q.x).abs() + (p.y + q.y).abs() + (p.z + q.z).abs();
        assert!(d.min(d2) < 1e-5, "{p:?} != {q:?}");
    }

    #[test]
    fn parse_euler_and_quat() {
        let e = HeadTrackingFormat::Euler.parse(&[90.0, 0.0, 0.0]).unwrap();
        approx(e, HeadPose::from_euler_deg(90.0, 0.0, 0.0));
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let q = HeadTrackingFormat::Quat.parse(&[0.0, 0.0, h, h]).unwrap();
        approx(q, HeadPose::from_quat(h, 0.0, 0.0, h));
    }

    #[test]
    fn a_helper_source_takes_the_pose_from_osc_and_counts_as_tracking() {
        let mut t = HeadTracking {
            address: Some("/rot".into()),
            ..HeadTracking::default()
        };
        assert!(t.accepts_osc("/rot") && t.in_use());
        t.source = HeadTrackingSource::Nx;
        assert!(!t.accepts_osc("/rot"), "a helper source ignores OSC poses");
        t.address = None;
        assert!(t.in_use(), "a helper source tracks without an address");
        t.source = HeadTrackingSource::Osc;
        assert!(!t.in_use());
        for name in HeadTrackingSource::ALL {
            let source = HeadTrackingSource::parse(name).unwrap();
            assert_eq!(source.as_str(), name);
        }
        assert_eq!(HeadTrackingSource::parse("bogus"), None);
    }

    #[test]
    fn auto_picks_quat_for_four_floats_rotvec_for_three() {
        assert!(
            HeadTrackingFormat::Auto
                .parse(&[0.0, 0.0, 0.0, 1.0])
                .is_some()
        );
        assert!(HeadTrackingFormat::Auto.parse(&[0.0, 0.0, 0.0]).is_some());
        assert!(HeadTrackingFormat::Auto.parse(&[0.0]).is_none());
    }

    #[test]
    fn rotvec_recovers_unit_quaternion() {
        let p = rotvec_to_pose(0.0, 0.0, 0.0);
        approx(p, HeadPose::identity());
    }

    #[test]
    fn recenter_makes_current_orientation_forward() {
        let mut ht = HeadTracking {
            smoothing: 0.0,
            address: Some("/rot".into()),
            ..Default::default()
        };
        // Look 40° right, recenter: the rendered pose must become identity.
        let raw = HeadPose::from_euler_deg(40.0, 0.0, 0.0);
        ht.ingest(raw, HeadPose::identity(), std::time::Instant::now());
        ht.recenter().unwrap();
        let pose = ht.ingest(raw, HeadPose::identity(), std::time::Instant::now());
        approx(pose, HeadPose::identity());
    }

    #[test]
    fn smoothing_moves_only_partway() {
        let mut ht = HeadTracking {
            smoothing: 0.5,
            address: Some("/rot".into()),
            ..Default::default()
        };
        let raw = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        let p1 = ht.ingest(raw, HeadPose::identity(), std::time::Instant::now());
        // Halfway: not yet at the target, not still at identity.
        let target = ht.world_to_head(raw);
        approx_between(p1, HeadPose::identity(), target);
    }

    /// A sensor strapped on in some arbitrary orientation: after the three
    /// calibration poses, a real head yaw renders as that yaw — with no
    /// roll and no pitch leaking in — where the uncalibrated path renders
    /// a rotation about the wrong axis.
    #[test]
    fn three_pose_calibration_recovers_the_head_axes() {
        use std::time::Instant;
        // Mounting: head → sensor axes. v_sensor = mount · v_head.
        let mount =
            HeadPose::from_euler_deg(90.0, 0.0, 0.0).mul(HeadPose::from_euler_deg(0.0, 35.0, 20.0));
        // The sensor reports its own orientation: raw = head · mount⁻¹.
        let raw_for = |head: HeadPose| head.mul(mount.conjugate()).normalized();
        let mut ht = HeadTracking {
            smoothing: 0.0,
            address: Some("/rot".into()),
            ..Default::default()
        };
        let feed = |ht: &mut HeadTracking, head: HeadPose| {
            ht.ingest(raw_for(head), HeadPose::identity(), Instant::now())
        };
        feed(&mut ht, HeadPose::identity());
        assert_eq!(ht.calibrate(CalibrationStep::Front), Ok(false));
        feed(&mut ht, HeadPose::from_euler_deg(60.0, 0.0, 0.0)); // turn left
        assert_eq!(ht.calibrate(CalibrationStep::Left), Ok(false));
        assert_eq!(ht.calibration.step(), 2);
        feed(&mut ht, HeadPose::from_euler_deg(0.0, 40.0, 0.0)); // look up
        assert_eq!(ht.calibrate(CalibrationStep::Up), Ok(true));
        assert_eq!(ht.calibration.step(), 0);
        // Now a 35° yaw of the head must render as the inverse 35° yaw.
        let head = HeadPose::from_euler_deg(35.0, 0.0, 0.0);
        let pose = feed(&mut ht, head);
        approx(pose, head.conjugate());
        // A source dead ahead lands 35° to the right, level.
        let p = pose.rotate([0.0, 1.0, 0.0]);
        assert!(p[0] > 0.55 && p[0] < 0.6 && p[2].abs() < 1e-3, "{p:?}");
        // Without the calibration the same yaw is a rotation about the
        // mount's axis: not a pure yaw of the rendered pose.
        let mut plain = HeadTracking {
            smoothing: 0.0,
            address: Some("/rot".into()),
            ..Default::default()
        };
        feed(&mut plain, HeadPose::identity());
        plain.recenter().unwrap();
        let wrong = feed(&mut plain, head).rotate([0.0, 1.0, 0.0]);
        assert!(
            wrong[2].abs() > 0.1,
            "uncalibrated pose should leak out of the horizon: {wrong:?}"
        );
        // Reset forgets it.
        assert_eq!(ht.calibrate(CalibrationStep::Reset), Ok(false));
        assert_eq!(ht.axes(), HeadPose::identity());
    }

    /// Steps out of order, or poses without movement, are refused with a
    /// reason and leave the axes alone.
    #[test]
    fn calibration_refuses_bad_steps() {
        let mut ht = HeadTracking {
            address: Some("/rot".into()),
            ..Default::default()
        };
        // Before any sample: nothing to capture.
        assert!(ht.calibrate(CalibrationStep::Front).is_err());
        assert!(ht.recenter().is_err());
        assert_eq!(ht.calibration.step(), 0);
        ht.ingest(
            HeadPose::identity(),
            HeadPose::identity(),
            std::time::Instant::now(),
        );
        assert!(ht.calibrate(CalibrationStep::Left).is_err());
        assert!(ht.calibrate(CalibrationStep::Up).is_err());
        assert_eq!(ht.calibrate(CalibrationStep::Front), Ok(false));
        // No movement between front and left: refused.
        assert!(ht.calibrate(CalibrationStep::Left).is_err());
        assert_eq!(ht.axes(), HeadPose::identity());
        assert_eq!(CalibrationStep::from_str("Up"), Some(CalibrationStep::Up));
        assert_eq!(CalibrationStep::from_str("sideways"), None);
    }

    /// Same setting, same milliseconds, same pose — whatever the packet rate.
    #[test]
    fn smoothing_is_a_time_constant_not_a_packet_count() {
        use std::time::{Duration, Instant};
        let raw = HeadPose::from_euler_deg(60.0, 0.0, 0.0);
        let run = |hz: u32| -> HeadPose {
            let mut ht = HeadTracking {
                smoothing: 0.8,
                address: Some("/rot".into()),
                ..Default::default()
            };
            let t0 = Instant::now();
            let mut pose = HeadPose::identity();
            let n = hz / 5; // 200 ms of packets
            for k in 0..=n {
                let at = t0 + Duration::from_secs_f32(k as f32 / hz as f32);
                pose = ht.ingest(raw, pose, at);
            }
            pose
        };
        let (slow, fast) = (run(30), run(100));
        let d = (slow.w - fast.w).abs()
            + (slow.x - fast.x).abs()
            + (slow.y - fast.y).abs()
            + (slow.z - fast.z).abs();
        assert!(d < 0.02, "30 Hz and 100 Hz diverged after 200 ms: {d}");
        // And at the reference rate the per-packet step is what it always was.
        assert!((HeadTracking::step(0.8, 1.0 / 30.0) - 0.2).abs() < 1e-6);
        assert!((HeadTracking::step(0.0, 0.01) - 1.0).abs() < 1e-6);
    }

    /// A source that resumes after a long pause converges instead of
    /// teleporting: the step is capped at a quarter second's worth.
    #[test]
    fn a_long_pause_does_not_teleport() {
        use std::time::{Duration, Instant};
        let mut ht = HeadTracking {
            smoothing: 0.9,
            ..Default::default()
        };
        let raw = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        let t0 = Instant::now();
        let p1 = ht.ingest(raw, HeadPose::identity(), t0);
        let p2 = ht.ingest(raw, p1, t0 + Duration::from_secs(5));
        let target = ht.world_to_head(raw);
        approx_between(p2, HeadPose::identity(), target);
        let expected = HeadTracking::step(0.9, MAX_STEP_S);
        assert!(
            expected < 1.0,
            "the capped step must still be partial: {expected}"
        );
    }

    fn approx_between(p: HeadPose, a: HeadPose, b: HeadPose) {
        let da = (p.w - a.w).abs() + (p.x - a.x).abs() + (p.y - a.y).abs() + (p.z - a.z).abs();
        let db = (p.w - b.w).abs() + (p.x - b.x).abs() + (p.y - b.y).abs() + (p.z - b.z).abs();
        assert!(
            da > 1e-3 && db > 1e-3,
            "expected strictly between endpoints"
        );
    }

    /// A payload that is no orientation is not a sample, in any format: it
    /// must not arm a recenter or a calibration step as the identity would.
    #[test]
    fn a_payload_that_is_no_orientation_is_not_a_sample() {
        use HeadTrackingFormat::{Auto, Euler, Quat, RotVec};
        let (nan, inf) = (f32::NAN, f32::INFINITY);
        let refused: [(HeadTrackingFormat, &[f32]); 20] = [
            (Quat, &[0.0, 0.0, 0.0, 0.0]),
            (Auto, &[0.0, 0.0, 0.0, 0.0]),
            (Quat, &[1e-6, 0.0, 0.0, 1e-6]),
            (Quat, &[0.0, nan, 0.0, 1.0]),
            (Quat, &[0.0, 0.0, 0.0, inf]),
            (Quat, &[f32::MAX, f32::MAX, 0.0, 0.0]),
            (Auto, &[0.0, 0.0, nan, 1.0]),
            (Auto, &[nan, 0.0, 0.0]),
            (RotVec, &[0.0, inf, 0.0]),
            (RotVec, &[0.0, 0.0]),
            (Euler, &[nan, 0.0, 0.0]),
            (Euler, &[0.0, 0.0, -inf]),
            (Euler, &[10.0, 0.0]),
            (Quat, &[0.0, 0.0, 1.0]),
            (RotVec, &[3e19, 3e19, 3e19]),
            (Auto, &[f32::MAX, 0.0, 0.0]),
            (RotVec, &[2.0, 0.0, 0.0]),
            (Auto, &[2.0, 0.0, 0.0]),
            (RotVec, &[0.6, 0.6, 0.6]),
            (Auto, &[0.0, 1.01, 0.0]),
        ];
        for (format, args) in refused {
            assert!(format.parse(args).is_none(), "{format:?} {args:?}");
        }
        // The genuine identity is an orientation, in every format, and so is
        // a quaternion that is not quite a unit one.
        let identity: [(HeadTrackingFormat, &[f32]); 5] = [
            (Quat, &[0.0, 0.0, 0.0, 1.0]),
            (Auto, &[0.0, 0.0, 0.0, 1.0]),
            (Auto, &[0.0, 0.0, 0.0]),
            (RotVec, &[0.0, 0.0, 0.0]),
            (Euler, &[0.0, 0.0, 0.0]),
        ];
        for (format, args) in identity {
            approx(format.parse(args).unwrap(), HeadPose::identity());
        }
        approx(
            Quat.parse(&[0.0, 0.0, 0.0, 0.5]).unwrap(),
            HeadPose::identity(),
        );
        // A half turn is the longest rotation vector, rounding included.
        for half_turn in [[1.0, 0.0, 0.0], [0.0, 1.0002, 0.0], [0.6, 0.0, 0.8]] {
            let [x, y, z] = half_turn;
            for format in [RotVec, Auto] {
                let pose = format.parse(&half_turn).unwrap();
                assert!(pose.w.abs() < 0.02, "{half_turn:?}: {pose:?}");
                let n = (x * x + y * y + z * z).sqrt();
                approx(pose, HeadPose::from_quat(0.0, x / n, y / n, z / n));
            }
        }
        // What was parsed is what a capture needs.
        let mut ht = HeadTracking {
            address: Some("/rot".into()),
            ..Default::default()
        };
        let raw = Quat.parse(&[0.0, 0.0, 0.0, 1.0]).unwrap();
        ht.ingest(raw, HeadPose::identity(), std::time::Instant::now());
        assert!(ht.recenter().is_ok());
    }

    /// A reference and a calibration describe how one sensor sits on the
    /// head: each source keeps its own, and a capture goes to the sensor
    /// that supplied the sample.
    #[test]
    fn each_source_keeps_the_frame_of_its_own_sensor() {
        let now = std::time::Instant::now;
        let turned = HeadPose::from_euler_deg(40.0, 0.0, 0.0);
        let axes = HeadPose::from_euler_deg(0.0, 0.0, 90.0);
        let mut ht = HeadTracking {
            smoothing: 0.0,
            address: Some("/rot".into()),
            ..Default::default()
        };
        ht.ingest(turned, HeadPose::identity(), std::time::Instant::now());
        ht.recenter().unwrap();
        ht.capture(|frame| frame.axes = axes).unwrap();
        let osc = SensorFrame {
            reference: turned,
            axes,
        };
        assert_eq!(ht.frame_of(HeadTrackingSource::Osc), osc);

        // Another sensor starts neutral: its poses are not read through the
        // first one's frame.
        for source in [HeadTrackingSource::Nx, HeadTrackingSource::Sony] {
            ht.source = source;
            ht.forget_samples();
            assert_eq!(
                (ht.reference(), ht.axes()),
                (HeadPose::identity(), HeadPose::identity())
            );
            let pose = ht.ingest(turned, HeadPose::identity(), std::time::Instant::now());
            approx(pose, ht.world_to_head(turned));
            approx(
                pose,
                HeadTracking {
                    source,
                    ..Default::default()
                }
                .world_to_head(turned),
            );
        }

        // Its captures are its own, a calibration reset included…
        let other = HeadPose::from_euler_deg(-70.0, 0.0, 0.0);
        ht.ingest(other, HeadPose::identity(), now());
        ht.recenter().unwrap();
        assert_eq!(ht.reference(), other);
        assert_eq!(ht.frame_of(HeadTrackingSource::Osc), osc);
        assert_eq!(ht.frame_of(HeadTrackingSource::Nx), SensorFrame::default());
        ht.source = HeadTrackingSource::Osc;
        ht.forget_samples();
        ht.calibrate(CalibrationStep::Reset).unwrap();
        assert_eq!(ht.axes(), HeadPose::identity());
        assert_eq!(ht.reference(), turned, "a reset keeps the reference");
        // …and each one comes back as it was left.
        ht.source = HeadTrackingSource::Sony;
        assert_eq!(ht.reference(), other);
        for (i, source) in HeadTrackingSource::EACH.into_iter().enumerate() {
            assert_eq!(source.index(), i);
            assert_eq!(HeadTrackingSource::ALL[i], source.as_str());
        }
    }

    /// A frame belongs to a sensor, not to a source: two OSC addresses or
    /// two Sony ports are two sensors. However the selection travels
    /// between them (tracking turned off in between, a batch of writes that
    /// comes back where it started), each sensor reads its own frame and
    /// never another's, and a capture is filed under the sensor that
    /// supplied it.
    #[test]
    fn a_frame_follows_its_sensor_through_every_selection() {
        use HeadTrackingSource::{Nx, Osc, Sony};
        let now = std::time::Instant::now;
        let turned = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        let mut ht = HeadTracking {
            smoothing: 0.0,
            address: Some("/a".into()),
            ..Default::default()
        };
        ht.ingest(turned, HeadPose::identity(), std::time::Instant::now());
        ht.recenter().unwrap();
        let a = ht.sensor().unwrap();
        assert_eq!(ht.captured.as_ref(), Some(&a));

        // Off, then another address: a sensor never captured from.
        ht.address = None;
        assert_eq!(ht.sensor(), None);
        assert_eq!(ht.frame(), SensorFrame::default());
        ht.address = Some("/b".into());
        assert_eq!(ht.reference(), HeadPose::identity());
        approx(
            ht.ingest(HeadPose::identity(), HeadPose::identity(), now()),
            HeadPose::identity(),
        );
        // /a → /b → /a: nothing of /a's is lost on the way.
        ht.address = Some(" /a ".into());
        assert_eq!(ht.reference(), turned, "the same address, spaces aside");

        // The same for the ports of the Sony source.
        ht.source = Sony;
        ht.forget_samples();
        ht.ingest(turned, HeadPose::identity(), std::time::Instant::now());
        ht.calibrate(CalibrationStep::Front).unwrap();
        let sony_4243 = ht.frame();
        assert_eq!(sony_4243.reference, turned);
        ht.sony_port = 5000;
        assert_eq!(ht.frame(), SensorFrame::default());
        ht.calibrate(CalibrationStep::Reset).unwrap();
        assert_eq!(
            ht.captured,
            SensorId::of(Sony, None, 5000),
            "a reset is the capture of the port in use"
        );
        ht.sony_port = DEFAULT_SONY_PORT;
        assert_eq!(ht.frame(), sony_4243, "the reset left the other port alone");

        // The one Nx sensor, and the OSC one untouched by all of it.
        ht.source = Nx;
        assert_eq!(ht.frame(), SensorFrame::default());
        assert_eq!(ht.frame_of(Osc).reference, turned);

        // No sensor, no capture: nothing is filed under none.
        let mut off = HeadTracking {
            last_raw: Some(turned),
            ..HeadTracking::default()
        };
        assert!(off.recenter().is_err());
        assert!(off.calibrate(CalibrationStep::Front).is_err());
        assert!(off.calibrate(CalibrationStep::Reset).is_err());
        assert_eq!(off.captured, None);
        assert_eq!(off.frames.iter().count(), 0);
    }

    /// The frames kept stay bounded, the sensor in use's last.
    #[test]
    fn the_frames_kept_are_bounded() {
        let mut frames = KnownFrames::default();
        let frame = SensorFrame {
            reference: HeadPose::from_euler_deg(10.0, 0.0, 0.0),
            axes: HeadPose::identity(),
        };
        let sony = |port| SensorId::of(HeadTrackingSource::Sony, None, port).unwrap();
        for port in 0..(KnownFrames::MAX as u16 + 4) {
            assert_eq!(
                frames.set(sony(port), frame),
                (port as usize) < KnownFrames::MAX
            );
        }
        // Full: a new sensor is refused, every frame learnt stays, and a
        // known one is still updated.
        assert_eq!(frames.iter().count(), KnownFrames::MAX);
        assert_eq!(frames.get(&sony(0)), Some(frame));
        assert_eq!(frames.get(&sony(KnownFrames::MAX as u16)), None);
        assert!(frames.set(sony(0), SensorFrame::default()));
        assert_eq!(frames.get(&sony(0)), Some(SensorFrame::default()));
        assert!(frames.set(sony(0), frame));

        // Through captures: the 17th OSC address recentred is refused with
        // an error, and the first one keeps its reference.
        let turned = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        let mut ht = HeadTracking::default();
        for n in 0..=KnownFrames::MAX {
            ht.address = Some(format!("/s{n}").into());
            ht.ingest(turned, HeadPose::identity(), std::time::Instant::now());
            let recentred = ht.recenter();
            assert_eq!(recentred.is_ok(), n < KnownFrames::MAX, "{n}");
            if n == KnownFrames::MAX {
                assert_eq!(ht.captured.as_ref().and_then(|s| s.address()), Some("/s15"));
            }
            // A reset of the 17th, never captured from, leaves it neutral:
            // kept apart, not refused for the learnt ones (a reset keeps
            // the reference, so the 16 others stay learnt).
            assert!(ht.calibrate(CalibrationStep::Reset).is_ok(), "{n}");
        }
        ht.ingest(
            HeadPose::identity(),
            HeadPose::identity(),
            std::time::Instant::now(),
        );
        assert!(ht.recenter().is_ok());
        assert_eq!(ht.frame(), SensorFrame::default());
        // Learnt past the bound, from the 17th's neutral frame: refused,
        // and it stays neutral.
        ht.ingest(turned, HeadPose::identity(), std::time::Instant::now());
        assert!(ht.recenter().is_err());
        assert_eq!(ht.frame(), SensorFrame::default());
        ht.address = Some("/s0".into());
        assert_eq!(ht.frame().reference, turned);
        // A copy shares the list.
        let copy = frames.clone();
        assert!(Arc::ptr_eq(&copy.0, &frames.0));
    }

    /// Neutral frames (the running config's sensors, seeded at boot; a
    /// reset) take no room from the sensors the user calibrates, and are
    /// bounded on their own.
    #[test]
    fn neutral_frames_are_bounded_apart_from_learnt_ones() {
        let mut frames = KnownFrames::default();
        let learnt = SensorFrame {
            reference: HeadPose::from_euler_deg(10.0, 0.0, 0.0),
            axes: HeadPose::identity(),
        };
        let osc =
            |n: usize| SensorId::of(HeadTrackingSource::Osc, Some(&format!("/s{n}")), 0).unwrap();
        let sony = |port| SensorId::of(HeadTrackingSource::Sony, None, port).unwrap();
        // Seeded neutral: the default Sony port and Nx.
        assert!(frames.set(sony(0), SensorFrame::default()));
        let nx = SensorId::of(HeadTrackingSource::Nx, None, 0).unwrap();
        assert!(frames.set(nx.clone(), SensorFrame::default()));
        for n in 0..KnownFrames::MAX {
            assert!(frames.set(osc(n), learnt), "{n}");
        }
        assert!(!frames.set(osc(KnownFrames::MAX), learnt));
        // A seeded sensor calibrated now is one learnt more: refused.
        assert!(!frames.set(nx.clone(), learnt));
        assert_eq!(frames.get(&nx), Some(SensorFrame::default()));
        // A learnt one reset frees its room.
        assert!(frames.set(osc(0), SensorFrame::default()));
        assert!(frames.set(nx.clone(), learnt));
        // Neutral ones stop at their own bound.
        let mut port = 1;
        while frames
            .iter()
            .filter(|(_, f)| *f == SensorFrame::default())
            .count()
            < KnownFrames::MAX_NEUTRAL
        {
            assert!(frames.set(sony(port), SensorFrame::default()));
            port += 1;
        }
        assert!(!frames.set(sony(port), SensorFrame::default()));
        // Nor can a learnt frame be reset past it; it stays learnt.
        assert!(!frames.set(nx.clone(), SensorFrame::default()));
        assert_eq!(frames.get(&nx), Some(learnt));
        assert_eq!(
            frames.iter().count(),
            KnownFrames::MAX + KnownFrames::MAX_NEUTRAL
        );
    }

    /// The sensors seeded neutral at boot (one per source) take no room
    /// from the user's captures: 16 sensors calibrated to identity (already
    /// aligned with the head) and 16 calibrated otherwise all fit.
    #[test]
    fn seeded_sensors_leave_every_slot_to_the_users_captures() {
        let mut frames = KnownFrames::default();
        let neutral = SensorFrame::default();
        let learnt = SensorFrame {
            reference: HeadPose::from_euler_deg(10.0, 0.0, 0.0),
            axes: HeadPose::identity(),
        };
        let osc =
            |n: usize| SensorId::of(HeadTrackingSource::Osc, Some(&format!("/s{n}")), 0).unwrap();
        // Seeded: the configured address, the default Sony port and Nx.
        assert!(frames.set(osc(0), neutral));
        let sony = SensorId::of(HeadTrackingSource::Sony, None, 0).unwrap();
        assert!(frames.set(sony, neutral));
        let nx = SensorId::of(HeadTrackingSource::Nx, None, 0).unwrap();
        assert!(frames.set(nx, neutral));
        for n in 1..=KnownFrames::MAX {
            assert!(frames.set(osc(n), neutral), "aligned {n}");
        }
        assert!(!frames.set(osc(KnownFrames::MAX + 1), neutral));
        for n in 100..100 + KnownFrames::MAX {
            assert!(frames.set(osc(n), learnt), "calibrated {n}");
        }
        assert!(!frames.set(osc(200), learnt));
    }

    /// A status is about one selection of a helper: the same source and
    /// port chosen again is another one, which the old status is not shown
    /// for.
    #[test]
    fn a_status_is_shown_for_the_selection_it_is_about_only() {
        let mut tracking = HeadTracking {
            source: HeadTrackingSource::Sony,
            sony_port: 4251,
            helper_selection: 7,
            ..Default::default()
        };
        let report = HeadTrackerReport {
            status: HeadTrackerStatus::engine(HelperState::Receiving, None),
            about: HelperSpec::from_tracking(&tracking),
            selection: tracking.helper_selection,
        };
        assert!(report.shown_for(&tracking, true).is_some());
        assert!(report.shown_for(&tracking, false).is_none());
        // Every way for the options to call for another helper.
        let others: [&dyn Fn(&mut HeadTracking); 4] = [
            &|t| t.helper_selection += 1,
            &|t| t.sony_port = 4243,
            &|t| t.source = HeadTrackingSource::Nx,
            &|t| t.source = HeadTrackingSource::Osc,
        ];
        for (i, change) in others.iter().enumerate() {
            let mut other = tracking.clone();
            change(&mut other);
            assert!(report.shown_for(&other, true).is_none(), "change {i}");
        }
        // What the helper does not read leaves it the same one.
        tracking.smoothing = 0.5;
        tracking.address = Some("/rot".into());
        assert!(report.shown_for(&tracking, true).is_some());
        // A status about no helper in particular is shown for any.
        let general = HeadTrackerReport {
            status: HeadTrackerStatus::engine(HelperState::Error, None),
            about: None,
            selection: 0,
        };
        assert!(general.shown_for(&tracking, true).is_some());
    }
}
