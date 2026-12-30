//! One packet through a format bridge, as every host of the renderer decodes
//! it: the embedded engine, inline or on its decode thread (`engine.rs`), the
//! standalone renderer's decoder thread (`src/cli/decode/decoder_thread.rs`)
//! and its PipeWire sink's bridge worker (`src/cli/decode/live_bridge.rs`).
//!
//! What they have in common lives here, so the hosts cannot drift apart:
//! timing the decode, the length of what it decoded, when the bridge's
//! declaration has to be read with the packet, and when the DRC mode the user
//! asked for has to be pushed to the bridge.

use crate::bridge_loader::configure_log_level;
use crate::bridge_set::BridgeSet;
use bridge_api::{RChannelLabel, RChannelPose, RDecodedFrame, RInputTransport, RPushResult};
use log::LevelFilter;
use std::time::Instant;

/// What a bridge declares about the current presentation beyond its labels:
/// the poses it states for its channels (`FormatBridge::fixed_channel_poses`),
/// its source family, which selects the placement policy
/// (`FormatBridge::source_family`), the name it gives the format
/// (`FormatBridge::source_label`) and the tags it puts on some of its
/// channels (`FormatBridge::channel_tags`), and the evaluation grid it hints
/// (`FormatBridge::vbap_cartesian_defaults` and `preferred_vbap_table_mode`:
/// with several bridges, each stream's own, see `renderer::evaluation_grid`).
///
/// Read right after the packet that may change it, and carried with that
/// packet: a host that decodes on a thread of its own renders a frame while
/// the bridge is already on later packets, so reading it then would match a
/// frame with a later packet's declaration.
#[derive(Clone, Debug, Default)]
pub struct Declaration {
    pub poses: Vec<RChannelPose>,
    pub family: String,
    pub label: String,
    pub tags: Vec<ChannelTag>,
    pub grid: Option<renderer::evaluation_grid::BridgeHint>,
}

impl Declaration {
    pub fn read(bridge: &BridgeSet) -> Self {
        Self {
            grid: Some(renderer::evaluation_grid::BridgeHint {
                grid: renderer::evaluation_grid::EvaluationGrid::from_hint(
                    bridge.vbap_cartesian_defaults(),
                    bridge.preferred_vbap_table_mode(),
                ),
                bridge: bridge.active_index(),
            }),
            poses: bridge.fixed_channel_poses().into_iter().collect(),
            family: bridge.source_family().as_str().to_owned(),
            label: bridge.source_label().as_str().to_owned(),
            tags: bridge
                .channel_tags()
                .into_iter()
                .map(ChannelTag::from)
                .collect(),
        }
    }
}

/// A bridge's tag on some of its channels (`bridge_api::RChannelTag`), owned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelTag {
    /// What the channels carry: [`ChannelTag::DIALOGUE`], or a kind this
    /// renderer does not know yet and ignores.
    pub kind: String,
    /// BCP 47, empty when the stream states none.
    pub language: String,
    /// The stream's name for them, empty when it states none.
    pub label: String,
    /// Indices into the frame's channels.
    pub channels: Vec<usize>,
}

impl ChannelTag {
    /// The dialogue a format codes apart from the rest of the programme.
    pub const DIALOGUE: &'static str = "dialogue";
}

impl From<bridge_api::RChannelTag> for ChannelTag {
    fn from(tag: bridge_api::RChannelTag) -> Self {
        Self {
            kind: tag.kind.into_string(),
            language: tag.language.into_string(),
            label: tag.label.into_string(),
            channels: tag.channels.iter().map(|&c| c as usize).collect(),
        }
    }
}

/// Decides which packets carry the bridge's [`Declaration`]: the first one of a
/// stream, or since the host forgot the declaration it had; one the bridge
/// reset on; and one with a frame that starts a segment or changes the channel
/// labels. Between those, a steady stream compares one short slice per frame
/// and never calls into the bridge.
pub struct DeclarationTracker {
    last_labels: Vec<RChannelLabel>,
    fresh: bool,
}

impl Default for DeclarationTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DeclarationTracker {
    pub fn new() -> Self {
        Self {
            last_labels: Vec::new(),
            fresh: true,
        }
    }

    /// The host has forgotten the labels it read the declaration for (a reset,
    /// a new stream): the next packet's labels are new to it, even when they
    /// are the ones before.
    pub fn forget(&mut self) {
        self.fresh = true;
    }

    /// The index of the first frame of `result` the declaration read after it
    /// belongs to, or `None` when no frame needs it. A packet that starts over
    /// (fresh, or the bridge reset) needs it from its first frame; when it has
    /// no frame at all, the next packet with frames still counts as new.
    pub fn first_frame_needing_it(&mut self, result: &RPushResult) -> Option<usize> {
        let mut first = None;
        if std::mem::take(&mut self.fresh) || result.did_reset {
            self.last_labels.clear();
            first = Some(0);
        }
        for (i, frame) in result.frames.iter().enumerate() {
            if frame.is_new_segment || frame.channel_labels[..] != self.last_labels[..] {
                first.get_or_insert(i);
                self.last_labels.clear();
                self.last_labels.extend_from_slice(&frame.channel_labels);
            }
        }
        first
    }
}

/// One packet the bridge has decoded.
pub struct DecodedPacket {
    pub result: RPushResult,
    /// Time spent in the bridge's decode.
    pub decode_ms: f32,
    /// The bridge's declaration as it stood right after this packet, when a
    /// [`DeclarationTracker`] said a frame needs it.
    pub declaration: Option<Declaration>,
    /// The first frame of `result` the declaration belongs to.
    pub declaration_frame: usize,
}

impl DecodedPacket {
    /// The packet's decode time spread evenly over its frames, so a meter fed
    /// per frame reports the same figure whatever the codec's packet size.
    pub fn decode_ms_per_frame(&self) -> f32 {
        self.decode_ms / self.result.frames.len().max(1) as f32
    }

    /// Whether the packet decoded to any audio: a frame may be metadata alone,
    /// so that there are frames does not say it.
    pub fn has_samples(&self) -> bool {
        let mut frames = self.result.frames.iter();
        frames.any(|frame| frame.sample_count > 0)
    }

    /// The audio the packet decoded to, in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.result.frames.iter().map(frame_duration_secs).sum()
    }
}

/// A frame's length in seconds; 0 when it states no sampling frequency.
pub fn frame_duration_secs(frame: &RDecodedFrame) -> f64 {
    if frame.sampling_frequency == 0 {
        return 0.0;
    }
    f64::from(frame.sample_count) / f64::from(frame.sampling_frequency)
}

/// Push one packet through `bridge` and time it. The bridge's declaration is
/// read right after it when `tracker` says a frame needs it, and travels with
/// the packet: the host applies it from [`DecodedPacket::declaration_frame`]
/// on, and keeps it until the next one.
pub fn decode_packet(
    bridge: &mut BridgeSet,
    data: &[u8],
    transport: RInputTransport,
    data_type: u8,
    tracker: &mut DeclarationTracker,
) -> DecodedPacket {
    let started = Instant::now();
    let result = bridge.push_packet(data, transport, data_type);
    let decode_ms = started.elapsed().as_secs_f32() * 1000.0;
    let declaration_frame = tracker.first_frame_needing_it(&result);
    DecodedPacket {
        declaration: declaration_frame.map(|_| Declaration::read(bridge)),
        declaration_frame: declaration_frame.unwrap_or(0),
        result,
        decode_ms,
    }
}

/// The DRC mode last pushed to a bridge, so a host pushes the one the user
/// asked for only when it changes. The requested mode lives in the live
/// params the control thread writes; [`update`](Self::update) compares it
/// where it stands, in the host's read of them, and copies it only on a
/// change, so a steady stream neither allocates nor calls into the bridge.
///
/// The first update always reports a change: a bridge starts on its own
/// default, which is not necessarily the one requested.
#[derive(Debug, Default)]
pub struct DrcModeSync {
    mode: String,
    synced: bool,
}

impl DrcModeSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `requested` differs from the mode last recorded here (always
    /// true the first time); when it does, it becomes [`mode`](Self::mode).
    pub fn update(&mut self, requested: &str) -> bool {
        if self.synced && self.mode == requested {
            return false;
        }
        self.mode.clear();
        self.mode.push_str(requested);
        self.synced = true;
        true
    }

    /// The mode last recorded by [`update`](Self::update); empty before it.
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// Bring `bridge` in line with `requested`: push it when it changed.
    pub fn apply(&mut self, requested: &str, bridge: &mut BridgeSet) {
        if self.update(requested) {
            bridge.set_drc_mode(self.mode.as_str());
        }
    }
}

/// The host's log level last pushed to a bridge (`log_level`, see
/// [`configure_log_level`]), so the bridge follows a level changed at runtime
/// (`log_level` over OSC) while a host pushes it only when it changes: one
/// atomic load and a compare per packet, no call into the bridge.
///
/// One per bridge instance, from [`open`](Self::open) when the bridge is
/// opened (`bridge_loader::open_bridges`), so the host does not send the level
/// the bridge was opened with again. A bridge that refuses the key predates
/// it and is not asked again. [`new`](Self::new) knows of no push: its first
/// update always reports a change.
#[derive(Debug, Default)]
pub struct LogLevelSync {
    level: Option<LevelFilter>,
    unsupported: bool,
}

impl LogLevelSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push `level` to a bridge that has just been opened, and remember it
    /// and whether the bridge took it.
    pub fn open(level: LevelFilter, bridge: &mut BridgeSet) -> Self {
        let mut sync = Self::new();
        sync.apply(level, bridge);
        sync
    }

    /// Whether `level` has to be pushed: it differs from the level last
    /// recorded here (always true the first time) and the bridge has not
    /// refused the key. When it does, it is recorded.
    pub fn update(&mut self, level: LevelFilter) -> bool {
        if self.unsupported || self.level == Some(level) {
            return false;
        }
        self.level = Some(level);
        true
    }

    /// Push the level last recorded by [`update`](Self::update) to `bridge`.
    pub fn push(&mut self, bridge: &mut BridgeSet) {
        if let Some(level) = self.level
            && !configure_log_level(bridge, level)
        {
            self.unsupported = true;
        }
    }

    /// Bring `bridge` in line with `level` (the host's,
    /// `live_log::current_runtime_level()`): push it when it changed.
    pub fn apply(&mut self, level: LevelFilter, bridge: &mut BridgeSet) {
        if self.update(level) {
            self.push(bridge);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use abi_stable::std_types::{ROption, RString, RVec};

    fn frame(labels: &[RChannelLabel], new_segment: bool) -> RDecodedFrame {
        RDecodedFrame {
            sampling_frequency: 48_000,
            sample_count: 40,
            channel_count: labels.len() as u32,
            pcm: RVec::new(),
            channel_labels: labels.iter().copied().collect(),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: ROption::RNone,
            is_new_segment: new_segment,
        }
    }

    fn push(frames: Vec<RDecodedFrame>, did_reset: bool) -> RPushResult {
        RPushResult {
            frames: RVec::from(frames),
            error_message: RString::new(),
            did_reset,
        }
    }

    #[test]
    fn the_declaration_follows_label_changes_resets_and_segments() {
        use RChannelLabel::{C, L, R};
        let stereo = [L, R];
        let three = [L, R, C];
        let mut t = DeclarationTracker::new();
        // First packet: from its first frame.
        assert_eq!(
            t.first_frame_needing_it(&push(vec![frame(&stereo, false)], false)),
            Some(0)
        );
        // Steady: never.
        let steady = (0..3).map(|_| frame(&stereo, false)).collect();
        assert_eq!(t.first_frame_needing_it(&push(steady, false)), None);
        // A label change inside the packet: from that frame.
        let change = vec![
            frame(&stereo, false),
            frame(&three, false),
            frame(&three, false),
        ];
        assert_eq!(t.first_frame_needing_it(&push(change, false)), Some(1));
        // A segment start with the same labels.
        let segment = vec![frame(&three, false), frame(&three, true)];
        assert_eq!(t.first_frame_needing_it(&push(segment, false)), Some(1));
        // A bridge reset with the same labels.
        assert_eq!(
            t.first_frame_needing_it(&push(vec![frame(&three, false)], true)),
            Some(0)
        );
        // Forgotten, then a packet with no frame: the next one is still new.
        t.forget();
        assert_eq!(t.first_frame_needing_it(&push(Vec::new(), false)), Some(0));
        assert_eq!(
            t.first_frame_needing_it(&push(vec![frame(&three, false)], false)),
            Some(0)
        );
    }

    #[test]
    fn the_drc_mode_is_reported_first_and_then_on_changes_only() {
        let mut sync = DrcModeSync::new();
        assert_eq!(sync.mode(), "");
        // First sight: even an empty request is pushed, the bridge's own
        // default being unknown.
        assert!(sync.update("Off"));
        assert_eq!(sync.mode(), "Off");
        assert!(!sync.update("Off"));
        assert!(sync.update("Portable"));
        assert_eq!(sync.mode(), "Portable");
        assert!(!sync.update("Portable"));
        assert!(sync.update("Off"));
        let mut fresh = DrcModeSync::new();
        assert!(fresh.update(""));
        assert!(!fresh.update(""));
    }

    #[test]
    fn packet_lengths_and_per_frame_decode_time() {
        let packet = DecodedPacket {
            result: push((0..4).map(|_| frame(&[], false)).collect(), false),
            decode_ms: 2.0,
            declaration: None,
            declaration_frame: 0,
        };
        assert!((packet.duration_secs() - 4.0 * 40.0 / 48_000.0).abs() < 1e-12);
        assert_eq!(packet.decode_ms_per_frame(), 0.5);
        let mut silent = frame(&[], false);
        silent.sampling_frequency = 0;
        assert_eq!(frame_duration_secs(&silent), 0.0);
    }

    /// A bridge that records each `configure` call, and refuses `log_level`
    /// like a bridge that predates it when `knows_log_level` is false.
    struct ConfigureRecorder {
        calls: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        knows_log_level: bool,
    }

    impl bridge_api::FormatBridge for ConfigureRecorder {
        fn push_packet(
            &mut self,
            _: abi_stable::std_types::RSlice<'_, u8>,
            _: RInputTransport,
            _: u8,
        ) -> RPushResult {
            push(Vec::new(), false)
        }
        fn reset(&mut self) {}
        fn is_ready(&self) -> bool {
            true
        }
        fn has_objects(&self) -> bool {
            false
        }
        fn configure(
            &mut self,
            key: abi_stable::std_types::RStr<'_>,
            value: abi_stable::std_types::RStr<'_>,
        ) -> bool {
            self.calls
                .lock()
                .unwrap()
                .push((key.as_str().to_owned(), value.as_str().to_owned()));
            self.knows_log_level || key.as_str() != "log_level"
        }
        fn coordinate_format(&self) -> bridge_api::RCoordinateFormat {
            bridge_api::RCoordinateFormat::Cartesian
        }
        fn vbap_cartesian_defaults(&self) -> bridge_api::RVbapCartesianDefaults {
            bridge_api::RVbapCartesianDefaults {
                x_size: 3,
                y_size: 3,
                z_size: 3,
                z_neg_size: 0,
                allow_negative_z: false,
            }
        }
        fn preferred_vbap_table_mode(&self) -> bridge_api::RVbapTableMode {
            bridge_api::RVbapTableMode::Cartesian
        }
        fn supported_drc_modes(&self) -> RVec<RString> {
            RVec::new()
        }
        fn set_drc_mode(&mut self, _: abi_stable::std_types::RStr<'_>) -> bool {
            false
        }
        fn fixed_channel_poses(&self) -> RVec<RChannelPose> {
            RVec::new()
        }
    }

    fn recorder(
        knows_log_level: bool,
    ) -> (
        BridgeSet,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    ) {
        let calls = std::sync::Arc::default();
        let bridge = BridgeSet::single(bridge_api::FormatBridge_TO::from_value(
            ConfigureRecorder {
                calls: std::sync::Arc::clone(&calls),
                knows_log_level,
            },
            abi_stable::sabi_trait::TD_Opaque,
        ));
        (bridge, calls)
    }

    #[test]
    fn the_log_level_is_pushed_first_and_then_on_changes_only() {
        let (mut bridge, calls) = recorder(true);
        let mut sync = LogLevelSync::new();
        for level in [
            LevelFilter::Info,
            LevelFilter::Info,
            LevelFilter::Debug,
            LevelFilter::Debug,
            LevelFilter::Off,
            LevelFilter::Trace,
        ] {
            sync.apply(level, &mut bridge);
        }
        let pushed: Vec<_> = calls.lock().unwrap().clone();
        let expected: Vec<_> = ["info", "debug", "off", "trace"]
            .into_iter()
            .map(|level| ("log_level".to_owned(), level.to_owned()))
            .collect();
        assert_eq!(pushed, expected);
    }

    #[test]
    fn a_bridge_without_the_log_level_key_is_asked_once() {
        let (mut bridge, calls) = recorder(false);
        let mut sync = LogLevelSync::new();
        for level in [LevelFilter::Info, LevelFilter::Debug, LevelFilter::Warn] {
            sync.apply(level, &mut bridge);
        }
        assert_eq!(
            *calls.lock().unwrap(),
            [("log_level".to_owned(), "info".to_owned())]
        );
    }

    /// The level a bridge was opened with is not sent again before its first
    /// packet, nor, when the bridge refused it, ever again.
    #[test]
    fn the_sync_from_opening_knows_what_the_bridge_was_sent() {
        for (knows_log_level, expected) in [(true, &["info", "debug"][..]), (false, &["info"][..])]
        {
            let (mut bridge, calls) = recorder(knows_log_level);
            let mut sync = LogLevelSync::open(LevelFilter::Info, &mut bridge);
            for level in [LevelFilter::Info, LevelFilter::Debug, LevelFilter::Debug] {
                sync.apply(level, &mut bridge);
            }
            let sent: Vec<_> = calls
                .lock()
                .unwrap()
                .iter()
                .map(|(_, v)| v.clone())
                .collect();
            assert_eq!(sent, expected, "bridge knows log_level: {knows_log_level}");
        }
    }
}
