//! The ABI between the orender host and its decoder bridges.
//!
//! A bridge loads only in a host built against the same `bridge_api` minor
//! version (`BRIDGE_API.md`, "Versioning"). Any change to what a bridge sees
//! across the boundary — a trait method, a root-module field, a field or a
//! variant of a type they exchange — bumps the minor; the
//! `tests/abi_baseline.rs` test fails a change that does not. A patch release
//! never changes the ABI.

#![allow(non_local_definitions)]

pub mod labels;

/// This crate's version, the `bridge_api` a host built against it loads
/// bridges of (same minor). Hosts publish it to their clients
/// (`/omniphony/state/render/bridge_api`, Studio's About box) so a bridge
/// that will not load can be matched against it before anyone reads a log.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

use abi_stable::{
    StableAbi, declare_root_module_statics,
    library::RootModule,
    package_version_strings, sabi_trait,
    sabi_types::VersionStrings,
    std_types::{RBox, ROption, RSlice, RStr, RString, RVec},
};

/// Transport wrapper used for the incoming bytes passed to a bridge.
#[repr(u8)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RInputTransport {
    Raw = 0,
    Iec61937 = 1,
}

/// What a bridge's [`BridgeLib::probe`] finds in the bytes it is shown.
#[repr(u8)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RProbeVerdict {
    /// A stream this bridge decodes starts at [`RProbe::offset`], validated
    /// by the bridge's own criteria (a header checksum, the next frame's
    /// sync at the declared size, …) within a bounded number of bytes.
    Claim = 0,
    /// A stream may start at [`RProbe::offset`], but its header is not
    /// complete yet: [`RProbe::needed`] says how many bytes from the offset
    /// the bridge needs before it can answer again.
    Pending = 1,
    /// No stream of this bridge starts before [`RProbe::offset`]: the host
    /// need not show it those bytes again.
    None = 2,
}

/// A bridge's answer to [`BridgeLib::probe`].
#[repr(C)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RProbe {
    pub verdict: RProbeVerdict,
    /// `Claim` / `Pending`: the offset, in the bytes shown, of the frame the
    /// stream starts with (not of its sync word). `None`: every byte before
    /// it is ruled out.
    pub offset: u32,
    /// `Pending` only: how many bytes from `offset` the bridge needs before
    /// it can answer again; more than it was shown. Zero otherwise.
    pub needed: u32,
}

impl RProbe {
    /// A validated stream start at `offset`.
    pub const fn claim(offset: u32) -> Self {
        Self {
            verdict: RProbeVerdict::Claim,
            offset,
            needed: 0,
        }
    }

    /// A possible start at `offset`, decidable once `needed` bytes from it
    /// are available.
    pub const fn pending(offset: u32, needed: u32) -> Self {
        Self {
            verdict: RProbeVerdict::Pending,
            offset,
            needed,
        }
    }

    /// Nothing of this bridge's before `offset`.
    pub const fn none(offset: u32) -> Self {
        Self {
            verdict: RProbeVerdict::None,
            offset,
            needed: 0,
        }
    }
}

/// ABI-stable log level used by bridges to forward diagnostics to the host.
#[repr(u8)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RLogLevel {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

/// Host-installed callback used by bridges to inject logs into the renderer pipeline.
pub type BridgeHostLogSink = extern "C" fn(level: RLogLevel, target: RStr<'_>, message: RStr<'_>);

/// ABI-stable spatial event (single object update for one frame).
#[repr(C)]
#[derive(StableAbi, Clone, Debug)]
pub struct REvent {
    pub id: u32,
    /// The sample this event takes effect on, on the clock of
    /// [`RMetadataFrame::sample_pos`]: the host starts the object's ramp on
    /// it, inside the frame or in a later one.
    pub sample_pos: u64,
    /// True when `pos` contains valid 3-D coordinates. A `false` event is a
    /// gain/ramp-only update for its object.
    pub has_pos: bool,
    /// Position payload, interpreted according to [`FormatBridge::coordinate_format`]:
    /// - Cartesian: `[x, y, z]` (ADM convention)
    /// - Polar: `[azimuth_deg, elevation_deg, distance]` with:
    ///   - `azimuth_deg`: 0°=front, -90°=left, +90°=right (wrapped in [-180°, +180°])
    ///   - `elevation_deg`: -90°=down, +90°=up
    ///   - `distance`: non-negative
    pub pos: [f64; 3],
    pub gain_db: i8,
    /// Object spatial extent per axis (width, depth, height), each normalised to
    /// `[0.0, 1.0]` per ETSI TS 103 420 §5.2.2 `object_size`.
    /// `[0.0, 0.0, 0.0]` denotes a point source. The renderer is responsible
    /// for reducing this triplet to a scalar spread according to its policy.
    pub size: [f64; 3],
    pub ramp_duration: u32,
}

/// Sparse object-name update keyed by object id (same id space as `REvent.id`
/// and `RObjectChannel.id`). Fixed channels are named by their label instead.
#[repr(C)]
#[derive(StableAbi, Clone)]
pub struct RNameUpdate {
    pub id: u32,
    pub name: RString,
}

/// ABI-stable channel label (speaker position), encoded as u8.
#[repr(u8)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RChannelLabel {
    L = 0,
    R = 1,
    C = 2,
    LFE = 3,
    Ls = 4,
    Rs = 5,
    Tfl = 6,
    Tfr = 7,
    Tsl = 8,
    Tsr = 9,
    Tbl = 10,
    Tbr = 11,
    Lsc = 12,
    Rsc = 13,
    Lb = 14,
    Rb = 15,
    Cb = 16,
    Tc = 17,
    Lsd = 18,
    Rsd = 19,
    Lw = 20,
    Rw = 21,
    Tfc = 22,
    LFE2 = 23,
    /// The channel carries dynamic-object audio; its position comes from the
    /// metadata events of the object bound to it via `RObjectChannel`.
    Object = 24,
    /// Front-left height: over the left front speaker at about 30° of
    /// elevation (ITU-R BS.2051 `U+030`, DTS-HD `Lh`, Auro-3D `HL`). The
    /// height tier, as distinct from the top tier above it (`Tfl`, at the
    /// ceiling corner): a format that places speakers on both tiers names
    /// them apart, and so does the renderer.
    Lh = 25,
    /// Front-right height (`U-030`, DTS-HD `Rh`, Auro-3D `HR`).
    Rh = 26,
    /// Centre height, over the centre speaker (`U+000`, DTS-HD `Ch`,
    /// Auro-3D `HC`).
    Ch = 27,
    /// Left surround height, over the left surround at ±110° (`U+110`,
    /// DTS-HD `Lhs`, Auro-3D `HLs`).
    Lhs = 28,
    /// Right surround height (`U-110`, DTS-HD `Rhs`, Auro-3D `HRs`).
    Rhs = 29,
    Unknown = 255,
}

/// Sparse declaration binding a dynamic object to the PCM channel that
/// carries its audio. Object ids are opaque, bridge-chosen and stable for the
/// lifetime of the object; this mapping is the only link between an id and
/// its channel. See `docs/channel-object-contract.md` ("ABI").
#[repr(C)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RObjectChannel {
    pub id: u32,
    pub channel: u32,
}

/// Metadata-driven gain automation for one fixed channel (e.g. OAMD bed
/// gains). Applied with the frame's `ramp_duration`.
#[repr(C)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RChannelGain {
    pub channel: u32,
    pub gain_db: i8,
}

/// Where a format says one of its fixed channels sits, as an absolute
/// direction from the listener.
///
/// A label names a speaker; this states the angle the format puts it at,
/// for formats that state one (Auro-3D's setup table, an ITU layout). The
/// renderer treats it as a *default* for that label — below the user's own
/// placement entry, above its built-in catalogue — and converts it so the
/// channel renders at exactly that angle whatever the room ratio is, the
/// way a polar entry of the placement layout does. It is never a per-frame
/// value: a bridge reports poses with its channel declaration, and the
/// host reads them only when the labels change. See
/// [`FormatBridge::fixed_channel_poses`].
///
/// Angles follow the polar convention of [`REvent::pos`]: azimuth 0° =
/// front, negative = left, positive = right, wrapped in [-180°, +180°];
/// elevation -90° = down, +90° = up. Distance is implied: the listener's
/// sphere.
#[repr(C)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq)]
pub struct RChannelPose {
    pub label: RChannelLabel,
    pub azimuth_deg: f32,
    pub elevation_deg: f32,
}

/// A tag a bridge puts on some of its frame's channels: what they carry,
/// beside the rest of the programme — the dialogue of a stream that codes it
/// apart from music and effects. A host may then treat them on their own (a
/// dialogue level); one that ignores the tag renders them like any other
/// channel, so a bridge splits out only what still sums back to the mix.
///
/// Declaration-level, like the labels: reported by
/// [`FormatBridge::channel_tags`], read when the labels change, after a
/// reset and at a segment start, never per frame.
///
/// Fields are strings so that a new kind, or a language, costs no ABI
/// change; a host ignores a kind it does not know.
#[repr(C)]
#[derive(StableAbi, Clone, Debug, PartialEq, Eq)]
pub struct RChannelTag {
    /// What the channels carry, lower case: `dialogue` today. Kinds named
    /// later (`music_effects`, a commentary…) leave older hosts unaffected.
    pub kind: RString,
    /// The content's language when the stream states it, as a BCP 47 tag
    /// (`fr`, `en-US`); empty when unknown. Lets a host tell an original
    /// version from a dub when a stream carries both.
    pub language: RString,
    /// What the stream calls these channels (`Dialogue`), for display;
    /// empty when it names nothing.
    pub label: RString,
    /// The tagged channels, as indices into [`RDecodedFrame::channel_labels`]
    /// — indices, not labels, since tagged channels usually repeat labels
    /// of the bed beside them (a dialogue `L`/`R`/`C` next to the bed's).
    pub channels: RVec<u32>,
}

/// A source family a bridge declares (see [`BridgeLib::source_families`]):
/// a format whose fixed channels share one placement policy in the
/// renderer. The renderer knows no format by name; every family but its own
/// (`generic`, the base the others inherit from, and `pcm`, its own PCM
/// input) comes from a bridge's catalogue.
#[repr(C)]
#[derive(StableAbi, Clone, Debug, PartialEq, Eq)]
pub struct RSourceFamily {
    /// The name [`FormatBridge::source_family`] returns and the config key
    /// (`render.placement.<name>`): lower case, stable across releases.
    pub name: RString,
    /// What a user interface calls the family (`Dolby`, `Auro-3D`).
    pub label: RString,
    /// The placement mode the family runs in when neither it nor the generic
    /// family sets one: `room` (channels at the room model's corners) or
    /// `sphere` (channels at the angles the format states). Anything else
    /// reads as `room`.
    pub default_mode: RString,
}

/// Spatial metadata for one payload within a decoded frame.
///
/// Describes dynamic objects only; fixed channels are fully described by
/// [`RDecodedFrame::channel_labels`] (channels carrying object audio are
/// labeled [`RChannelLabel::Object`]). Emitted only by formats that carry
/// dynamic objects — a fixed-only presentation sends no metadata frames.
#[repr(C)]
#[derive(StableAbi)]
pub struct RMetadataFrame {
    /// Position/gain/size events, keyed by object id.
    pub events: RVec<REvent>,
    /// Sparse object↔channel declaration: emitted on the first metadata
    /// frame, on any change, and after [`FormatBridge::reset`]. Consumers
    /// cache it unconditionally.
    pub object_channels: RVec<RObjectChannel>,
    /// Gain automation for fixed channels (empty when the format has none).
    pub channel_gains: RVec<RChannelGain>,
    /// Sparse object-name updates for this frame (same emission rules as
    /// `object_channels`).
    pub name_updates: RVec<RNameUpdate>,
    /// Base sample position for this metadata (= decoded_samples at frame start,
    /// without evo_sample_offset). Used for OSC timestamping, and the origin
    /// the host dates [`REvent::sample_pos`] from: an event at this sample
    /// takes effect on the frame's first sample.
    pub sample_pos: u64,
    /// Ramp duration in samples.
    pub ramp_duration: u32,
}

/// Full scale of [`RDecodedFrame::pcm`]: bridges hand out 24-bit samples
/// sign-extended into an `i32`, so unity is 2^23 and not `i32::MAX`. Anything
/// producing frames for the renderer has to scale to this, or it arrives 256×
/// too loud; anything reading them divides by it. A plain constant — no type
/// layout involved.
pub const I32_PCM_FULL_SCALE: i32 = 1 << 23;

/// A fully decoded audio frame: interleaved PCM + metadata.
#[repr(C)]
#[derive(StableAbi)]
pub struct RDecodedFrame {
    pub sampling_frequency: u32,
    pub sample_count: u32,
    pub channel_count: u32,
    /// PCM samples, interleaved: `[s0c0, s0c1, …, s0c(N-1), s1c0, …]`,
    /// 24-bit scaled (see [`I32_PCM_FULL_SCALE`]).
    pub pcm: RVec<i32>,
    /// One label per channel (length == channel_count).
    pub channel_labels: RVec<RChannelLabel>,
    /// One entry per metadata payload found in this access unit.
    pub metadata: RVec<RMetadataFrame>,
    /// Target Dynamic Range Control gain (linear, 1.0 = 0dB).
    pub drc_gain: f32,
    /// DRC ramp duration in samples.
    pub drc_ramp_duration: u32,
    /// Dialogue normalisation level in dBFS (updated from major sync).
    pub dialogue_level: ROption<i8>,
    /// True when the stream format changed mid-stream (new segment boundary).
    pub is_new_segment: bool,
}

/// Result returned by [`FormatBridge::push_packet`].
#[repr(C)]
#[derive(StableAbi)]
pub struct RPushResult {
    /// Decoded frames produced from this chunk (may be empty).
    pub frames: RVec<RDecodedFrame>,
    /// Non-empty when the bridge could not decode this chunk and did not
    /// recover. The engine treats it as a decode error for the call (its
    /// `process` fails); the live PipeWire input only logs it. Hosts create
    /// bridges with `strict = false` (see [`BridgeLib::new_bridge`]), where a
    /// bridge that recovers by resetting leaves this empty and sets
    /// `did_reset` instead.
    pub error_message: RString,
    /// True when the internal pipeline was reset (seek/sync loss recovery).
    pub did_reset: bool,
}

/// Coordinate representation used in [`REvent::pos`].
#[repr(u8)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RCoordinateFormat {
    Cartesian = 0,
    Polar = 1,
}

/// Default Cartesian VBAP grid dimensions suggested by the loaded bridge.
#[repr(C)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RVbapCartesianDefaults {
    pub x_size: u32,
    pub y_size: u32,
    pub z_size: u32,
    /// Cells below the floor (`z < 0`); 0 for none, in which case a
    /// below-floor position is clamped onto `z = 0` by a Cartesian table.
    pub z_neg_size: u32,
    pub allow_negative_z: bool,
}

impl RVbapCartesianDefaults {
    /// A balanced grid (62 × 62 × 15, nothing below the floor, no negative
    /// z): the hint the reference bridge declares and what a host with no
    /// bridge at all builds its renderer against. A bridge whose positions
    /// can go below the floor declares `allow_negative_z` on top of it. A
    /// constant, not part of the type's layout: adding it does not change
    /// the ABI.
    pub const BALANCED: Self = Self {
        x_size: 62,
        y_size: 62,
        z_size: 15,
        z_neg_size: 0,
        allow_negative_z: false,
    };
}

/// Preferred VBAP table mode suggested by the loaded bridge.
#[repr(u8)]
#[derive(StableAbi, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RVbapTableMode {
    Polar = 0,
    Cartesian = 1,
}

/// Format bridge trait — implemented by each plugin `.so`.
///
/// The bridge owns the full decode pipeline internally.
/// Call `push_packet` for each incoming chunk or packet; the bridge handles
/// format-specific validation, parsing, and metadata extraction.
#[sabi_trait]
pub trait FormatBridge: Send + Sync + 'static {
    /// Push one input unit and get back any fully decoded frames that became
    /// available.
    ///
    /// For [`RInputTransport::Raw`], `data_type` must be zero, and empty `data`
    /// says that the input ends there: the bridge gives what it was holding
    /// back, if anything.
    /// For [`RInputTransport::Iec61937`], `data` is the extracted IEC 61937
    /// payload and `data_type` is the transport data-type byte from the packet
    /// header. The bridge is responsible for validating whether it supports
    /// that payload type.
    fn push_packet(
        &mut self,
        data: RSlice<'_, u8>,
        transport: RInputTransport,
        data_type: u8,
    ) -> RPushResult;

    /// Reset the internal pipeline (call after a seek or stream discontinuity).
    fn reset(&mut self);

    /// `true` once at least one frame has been successfully decoded.
    fn is_ready(&self) -> bool;

    /// `true` while the current presentation carries dynamic objects.
    ///
    /// A live, observable fact about the stream: it may flip in either
    /// direction mid-stream (e.g. an extension substream appearing after a
    /// few frames, or disappearing) and must not be latched by callers.
    /// Before the first decoded frame it reports the best container-level
    /// guess. See `docs/channel-object-contract.md`.
    fn has_objects(&self) -> bool;

    /// Set a bridge-specific configuration option.
    ///
    /// Must be called before the first `push_packet`.
    /// Returns `true` if the key was recognised, `false` otherwise.
    /// Keys and their semantics are defined by each bridge implementation.
    fn configure(&mut self, key: RStr<'_>, value: RStr<'_>) -> bool;

    /// Declares how this bridge encodes [`REvent::pos`].
    ///
    /// Bridges should return a stable value for the lifetime of the instance.
    fn coordinate_format(&self) -> RCoordinateFormat;

    /// Default Cartesian VBAP grid dimensions for this bridge.
    ///
    /// These defaults are consumed by hosts when Cartesian VBAP table mode is enabled
    /// and explicit CLI/config values are not provided.
    fn vbap_cartesian_defaults(&self) -> RVbapCartesianDefaults;

    /// Preferred VBAP table mode for this bridge when the host did not receive an
    /// explicit CLI/config override.
    fn preferred_vbap_table_mode(&self) -> RVbapTableMode;

    /// Returns a list of supported DRC modes for this bridge.
    fn supported_drc_modes(&self) -> RVec<RString>;

    /// Selects a DRC mode for this bridge.
    ///
    /// Returns `true` if the mode was successfully applied.
    fn set_drc_mode(&mut self, mode: RStr<'_>) -> bool;

    /// The angles the current presentation's format states for its fixed
    /// channels, one entry per channel it states one for (see
    /// [`RChannelPose`]). Empty when the format states none, which is the
    /// common case: every fixed channel then takes the renderer's own
    /// catalogue pose for its label.
    ///
    /// Declaration-level, like the channel labels: the host reads it when
    /// [`RDecodedFrame::channel_labels`] change and after [`reset`], never
    /// per frame, so a bridge may build the list on each call. Entries whose
    /// label is not in the current frame's labels are ignored.
    ///
    /// Marks the end of the vtable's prefix. Methods after it carry a
    /// default body so that a bridge that does not implement them still
    /// builds; it still has to be rebuilt against the `bridge_api` minor that
    /// added them to load (see the crate documentation).
    ///
    /// [`reset`]: FormatBridge::reset
    #[sabi(last_prefix_field)]
    fn fixed_channel_poses(&self) -> RVec<RChannelPose>;

    /// The family the current presentation's format belongs to, for the
    /// renderer's per-family placement policy: `dolby` (AC-3, E-AC-3,
    /// TrueHD), `dts` (DTS, DTS-HD, DTS:X), `auro` (an unfolded Auro-3D
    /// carrier), `pcm` (plain multichannel PCM). Empty, the default, or a
    /// name the renderer does not know, means its generic family.
    ///
    /// Declaration-level like the labels: read when they change, never per
    /// frame. A bridge that does not implement it reads as generic.
    fn source_family(&self) -> RString {
        RString::new()
    }

    /// What the current presentation's format is called, for the host's
    /// track information: the carrier and the spatial layer decoded over
    /// it, as a listener would name them — `DTS-HD MA + DTS:X 7.1.4`,
    /// `DTS-HD MA + Auro-3D 11.1`, `Dolby TrueHD + Dolby Atmos`, `Dolby
    /// Digital Plus`. Empty, the default, means the bridge states none and
    /// the host composes its own from what it knows (its codec id, the
    /// object count).
    ///
    /// Declaration-level like the family: read when the labels change,
    /// never per frame, and naming what is actually decoded — a lossy
    /// carrier whose spatial layer the bridge cannot read is named as the
    /// carrier alone. A bridge that does not implement it states none.
    fn source_label(&self) -> RString {
        RString::new()
    }

    /// Tags on some of the current presentation's channels (see
    /// [`RChannelTag`]): the dialogue a format codes apart, so the host can
    /// set its level. Empty, the default, means nothing is tagged.
    ///
    /// Declaration-level like the poses: read when the frame's labels
    /// change, after [`reset`] and at a segment start, never per frame — so
    /// a bridge changes its tags only along with one of those. A bridge that
    /// does not implement it tags nothing.
    ///
    /// [`reset`]: FormatBridge::reset
    fn channel_tags(&self) -> RVec<RChannelTag> {
        RVec::new()
    }
}

/// Owned, heap-allocated bridge trait object.
pub type FormatBridgeBox = FormatBridge_TO<RBox<()>>;

/// Root module exported by each plugin `.so`.
#[repr(C)]
#[derive(StableAbi)]
#[sabi(kind(Prefix(prefix_ref = BridgeLibRef)))]
pub struct BridgeLib {
    /// Create a fresh bridge instance.
    ///
    /// - `strict`: legacy flag, kept for ABI compatibility. The hosts in this
    ///   repository always pass `false`, and a bridge may ignore it. A bridge
    ///   that honours it reports parse/decode errors through
    ///   [`RPushResult::error_message`] when it is `true`, instead of
    ///   recovering silently.
    ///
    /// Format-specific options (e.g. substream selection) are set afterwards
    /// via [`FormatBridge::configure`] before the first [`FormatBridge::push_packet`].
    pub new_bridge: extern "C" fn(strict: bool) -> FormatBridgeBox,
    /// Install a host log sink for bridge diagnostics. The host registers it
    /// right after loading the bridge.
    pub set_host_log_sink: extern "C" fn(usize),
    /// The source families this plugin's bridges declare (see
    /// [`RSourceFamily`]): every name [`FormatBridge::source_family`] can
    /// return, with what to call it and its default placement. The host
    /// reads it once, at load, so the families can be configured before any
    /// stream of theirs plays.
    ///
    /// A root-module field rather than a trait method: it describes the
    /// plugin, not a stream.
    pub source_families: extern "C" fn() -> RVec<RSourceFamily>,
    /// Where, if anywhere, a stream this plugin decodes starts in `data`, so
    /// that a host holding several bridges can route a stream to one of them
    /// (`BRIDGE_API.md`, "Probing"). Stateless and cheap: the host calls it
    /// before it creates or picks an instance, and only while a stream's
    /// route is undecided.
    ///
    /// - [`RInputTransport::Iec61937`]: `data` is a burst payload and
    ///   `data_type` its burst type; the answer is `Claim` at 0 for a burst
    ///   type this plugin decodes, `None` otherwise.
    /// - [`RInputTransport::Raw`]: `data` is a window of undecided bytes,
    ///   which may start mid-frame or end inside a header, and `data_type`
    ///   is zero. A `Claim` must be validated within the plugin's own
    ///   bounded probe length.
    pub probe:
        extern "C" fn(data: RSlice<'_, u8>, transport: RInputTransport, data_type: u8) -> RProbe,
    /// The `input_codec` names this plugin decodes (lower case, e.g.
    /// `"truehd"`, `"eac3"`), by which a host routes a stream whose codec it
    /// was told (a player knows it). Every name in it is one
    /// `configure("input_codec", …)` accepts.
    #[sabi(last_prefix_field)]
    pub input_codecs: extern "C" fn() -> RVec<RString>,
}

impl RootModule for BridgeLibRef {
    declare_root_module_statics! {BridgeLibRef}
    const BASE_NAME: &'static str = "format_bridge";
    const NAME: &'static str = "format_bridge";
    const VERSION_STRINGS: VersionStrings = package_version_strings!();
}
