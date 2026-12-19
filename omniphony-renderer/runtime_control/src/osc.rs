use crate::command_table::{self, Command};
use crate::context::RuntimeControlContext;
use crate::osc_contract;
use omniphony_geometry::f32 as geometry;
use rosc::{OscMessage, OscType};
use serde::Deserialize;
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone)]
pub enum BroadcastValue {
    Int(i32),
    Float(f32),
    Fff(f32, f32, f32),
    String(String),
    /// Several arguments of any type, as the state address's shape says.
    Args(Vec<OscType>),
    /// Raw bytes sent as a single OSC `blob` arg. Used for bulk binary payloads
    /// (e.g. the chunked, compressed speaker gain table) where text/float args
    /// would be far too verbose. Any framing (version, chunk index, …) is encoded
    /// inside the bytes by the producer.
    Blob(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct BroadcastUpdate {
    pub addr: String,
    pub value: BroadcastValue,
}

/// How the clients learn that a control write changed the live state.
///
/// Every write that marks the config dirty goes through one notification path
/// in the engine (`notify_changed` in `orender_engine::osc::dispatch`): mark
/// the config dirty, broadcast `/state/config/saved = 0` so the Save button
/// lights, then publish the new value to *every* registered client — not just
/// the one that sent it, which already knows. A change no Save is for
/// ([`ControlEffects::view`], [`ControlEffects::transient`]) takes the same
/// publication without the first two steps. The variants only differ in how the value travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Notify {
    /// Broadcast the full live-state bundle right away. For discrete edits (a
    /// toggle, a menu choice, a typed value).
    #[default]
    Snapshot,
    /// Let the bundle ride the OSC loop's live-state poll
    /// (`RendererControl::bump_live_state`, at most one bundle per poll tick),
    /// so a slider drag's burst of writes coalesces into a few bundles instead
    /// of one per tick.
    CoalescedSnapshot,
    /// Dirty flag and `/state/config/saved` only: the write publishes its value
    /// through a dedicated state address of its own (in `broadcasts`), and the
    /// next bundle carries it anyway.
    DirtyOnly,
}

#[derive(Debug, Clone, Default)]
pub struct ControlEffects {
    /// The write changed state the config file holds: mark it dirty and notify
    /// the clients, the way [`ControlEffects::notify`] says.
    pub mark_dirty: bool,
    /// The write changed live state that no Save is for
    /// (docs/persistence-policy.md): view state, which `persist` writes right
    /// away, or transient state, which is never written (a mute, a manual head
    /// pose). Publish it the way [`ControlEffects::notify`] says and leave the
    /// config clean.
    pub publish_only: bool,
    /// How clients learn about a `mark_dirty` or `publish_only` change.
    /// Ignored otherwise.
    pub notify: Notify,
    pub trigger_layout_recompute: bool,
    /// When `trigger_layout_recompute` is set, whether this change is
    /// evaluation-layer only (mode / grid resolution) — i.e. the backend geometry
    /// (triangulation + decorator metrics) is unchanged, so the recompute can
    /// reuse the existing gain models and rebuild only the evaluation wrapper.
    /// Default `false` = treat as a geometry change (full rebuild), which is the
    /// safe assumption; handlers known to be evaluation-only opt in.
    pub evaluation_only: bool,
    /// The change is where the evaluation grid comes from, alone: request
    /// the live grid (`RendererControl::request_live_grid`) instead of a
    /// rebuild, which it starts only when no topology on that grid is at
    /// hand.
    pub grid_request: bool,
    pub broadcasts: Vec<BroadcastUpdate>,
    pub log_message: Option<String>,
    /// Config fields to write straight to `config.yaml` (a targeted write, see
    /// [`crate::persist::persist_ops`]) instead of waiting for an explicit
    /// Save. The engine layer performs the I/O in
    /// `apply_control_effects`.
    pub persist: Vec<crate::persist::PersistOp>,
    /// Why the message, or part of it, was refused: returned to its sender
    /// (`/state/control_error`, `invalid_arguments`). The rest of the effects
    /// still apply, so a grouped write reports the pairs it dropped and keeps
    /// the ones it took.
    pub rejected: Option<String>,
    /// Why a well-formed message could not be applied in the engine's
    /// current state (a head-tracker capture the tracker's poses do not
    /// support: no pose yet, a step out of order, no turn or no nod):
    /// returned to its sender (`/state/control_error`, `not_applied`), so a
    /// client can tell it from a malformed command. `rejected` wins when both
    /// are set. The rest of the effects still apply.
    pub not_applied: Option<String>,
}

impl ControlEffects {
    /// A config edit announced the way `notify` says.
    pub fn dirty(notify: Notify) -> Self {
        Self {
            mark_dirty: true,
            notify,
            ..Self::default()
        }
    }

    /// A view change announced the way `notify` says, persisted right away by
    /// `persist` and never marking the config dirty.
    pub fn view(notify: Notify, persist: crate::persist::PersistOp) -> Self {
        Self {
            publish_only: true,
            notify,
            persist: vec![persist],
            ..Self::default()
        }
    }

    /// A transient change announced the way `notify` says: never persisted,
    /// never marking the config dirty.
    pub fn transient(notify: Notify) -> Self {
        Self {
            publish_only: true,
            notify,
            ..Self::default()
        }
    }

    /// A message refused whole, for `reason`: nothing changes.
    pub fn rejected(reason: impl Into<String>) -> Self {
        Self {
            rejected: Some(reason.into()),
            ..Self::default()
        }
    }

    /// A well-formed message that could not be applied now, for `reason`:
    /// nothing changes.
    pub fn not_applied(reason: impl Into<String>) -> Self {
        Self {
            not_applied: Some(reason.into()),
            ..Self::default()
        }
    }
}

/// The highest linear gain a client may set on the master or a speaker:
/// +12 dB, the bound the headphone ears already had (Studio's sliders stop at
/// 2, +6 dB). Without it a client could drive every output as hard as a
/// float carries, into the speakers and the listener's ears.
pub const MAX_LINEAR_GAIN: f32 = renderer::live_params::MAX_LINEAR_GAIN;

/// Validate and apply a master gain (linear) from any control address.
///
/// `/control/gain` and `/control/realtime/master_gain` used to write the field
/// each in their own way — the realtime path with no check at all, so a NaN or
/// negative gain went straight to the audio thread (and on to the config as a
/// NaN dB value). Both now land here. Returns the applied gain, or `None` when
/// the value is rejected (non-finite or negative: a negative linear gain is a
/// polarity flip, never what a gain control means; or above
/// [`MAX_LINEAR_GAIN`]).
pub fn set_master_gain(control: &renderer::live_params::RendererControl, gain: f32) -> Option<f32> {
    if !renderer::live_params::is_settable_gain(gain) {
        log::warn!("OSC master gain: rejected value {gain}");
        return None;
    }
    control.live.write().master_gain = gain;
    Some(gain)
}

// AdaptiveResamplingPatch / AudioConfigPatch / LiveInputPatch / InputConfigPatch
// moved to the `host_audio` crate alongside their dispatch handlers.

/// Deserialize an `Option<Option<T>>` so an explicit JSON `null` means "clear"
/// (`Some(None)`) while an absent field leaves the value untouched (`None`).
///
/// Plain `#[serde(default)]` can't express this: serde_json folds `null` into
/// the *outer* `None`, making an explicit "remove this cutoff" request from the
/// editor indistinguishable from "field not sent" — so a per-speaker crossover
/// cutoff could be changed but never blanked. Pair with
/// `#[serde(default, deserialize_with = "double_option")]`: `default` covers the
/// absent case (the helper is only called when the field is present).
fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LayoutSpeakerPatch {
    id: usize,
    name: Option<String>,
    coord_mode: Option<String>,
    x: Option<f32>,
    y: Option<f32>,
    z: Option<f32>,
    azimuth: Option<f32>,
    elevation: Option<f32>,
    distance: Option<f32>,
    spatialize: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    freq_low: Option<Option<f32>>,
    #[serde(default, deserialize_with = "double_option")]
    freq_high: Option<Option<f32>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LayoutAddSpeakerPatch {
    name: Option<String>,
    coord_mode: Option<String>,
    x: Option<f32>,
    y: Option<f32>,
    z: Option<f32>,
    azimuth: Option<f32>,
    elevation: Option<f32>,
    distance: Option<f32>,
    spatialize: Option<bool>,
    delay_ms: Option<f32>,
    /// The speaker's saved output gain, when the layout carries one.
    gain_db: Option<f32>,
    /// The speaker's room correction filter, when the layout carries one.
    correction_filter: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    freq_low: Option<Option<f32>>,
    #[serde(default, deserialize_with = "double_option")]
    freq_high: Option<Option<f32>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LayoutMoveSpeakerPatch {
    from: usize,
    to: usize,
}

/// Wholesale replacement of the editable layout: the full speaker set in one
/// message. Studio sends this when a layout is imported or a preset is selected,
/// instead of trying to morph the live layout with a fragile add/remove/move
/// sequence (which desynced Studio and the renderer and could empty the layout).
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LayoutReplacePatch {
    radius_m: Option<f32>,
    #[serde(default)]
    speakers: Vec<LayoutAddSpeakerPatch>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LayoutConfigPatch {
    radius_m: Option<f32>,
    replace_layout: Option<LayoutReplacePatch>,
    speaker_edits: Option<Vec<LayoutSpeakerPatch>>,
    add_speaker: Option<LayoutAddSpeakerPatch>,
    remove_speaker: Option<usize>,
    move_speaker: Option<LayoutMoveSpeakerPatch>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SpeakersRuntimePatch {
    id: usize,
    muted: Option<bool>,
    delay_ms: Option<f32>,
    /// Room correction filter file; `null` or an empty path removes it.
    #[serde(default, deserialize_with = "double_option")]
    correction_filter: Option<Option<String>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SpeakersConfigPatch {
    speaker_edits: Option<Vec<SpeakersRuntimePatch>>,
}

/// Payload bytes per gain-table chunk to a datagram client (excluding the
/// 8-byte version+index header), kept well under the UDP MTU once OSC blob
/// framing is added.
pub const GAINTABLE_CHUNK_BYTES: usize = 1024;

/// Payload bytes per gain-table chunk to a stream client (#680): the table in
/// a few packets rather than hundreds of datagrams, each well under the
/// stream's packet bound (`osc_contract::stream::MAX_PACKET`). Nothing is
/// lost on a stream, so the NACK path never has to resend these; when asked,
/// it chunks the same way for the same client.
pub const GAINTABLE_STREAM_CHUNK_BYTES: usize = 512 << 10;

/// Stable 31-bit id of a serialized table, so a re-request returns the same
/// version while a topology rebuild yields a new one.
pub fn gaintable_version(bytes: &[u8]) -> u32 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    (hasher.finish() & 0x7fff_ffff) as u32
}

/// Chunk an already-serialized gain table into OSC broadcasts: a `meta` header
/// (JSON: version, total_len, chunk_count, chunk_bytes) followed by `chunk` blobs,
/// each prefixed with `version` + chunk index, `chunk_bytes` of table each
/// ([`GAINTABLE_CHUNK_BYTES`] for a datagram client,
/// [`GAINTABLE_STREAM_CHUNK_BYTES`] for a stream one). `only = Some((version, missing))`
/// re-emits just those chunk indices when the version still matches (NACK resend),
/// else falls back to a full send. `None` = full send with `meta`.
///
/// Pure: deterministic for given bytes, so a NACK resend reproduces the same
/// chunking the client expects.
pub fn gaintable_chunk_broadcasts(
    bytes: &[u8],
    only: Option<(u32, Vec<u32>)>,
    chunk_bytes: usize,
) -> Vec<BroadcastUpdate> {
    let chunk_bytes = chunk_bytes.max(1);
    let version = gaintable_version(bytes);
    let chunk_count = bytes.len().div_ceil(chunk_bytes).max(1);

    // Decide which chunks to send + whether to (re)send the meta header.
    let (emit_meta, indices): (bool, Vec<usize>) = match &only {
        None => (true, (0..chunk_count).collect()),
        Some((req_version, missing)) if *req_version == version => (
            false,
            missing
                .iter()
                .map(|&i| i as usize)
                .filter(|&i| i < chunk_count)
                .collect(),
        ),
        // Version mismatch → the table changed under the client: full resend.
        Some(_) => (true, (0..chunk_count).collect()),
    };

    let mut out = Vec::with_capacity(indices.len() + 1);
    if emit_meta {
        let meta = serde_json::json!({
            "version": version,
            "total_len": bytes.len(),
            "chunk_count": chunk_count,
            "chunk_bytes": chunk_bytes,
        })
        .to_string();
        out.push(BroadcastUpdate {
            addr: osc_contract::STATE_DEBUG_SPEAKER_GAINTABLE_META.to_string(),
            value: BroadcastValue::String(meta),
        });
    }
    for ci in indices {
        let start = ci * chunk_bytes;
        let end = (start + chunk_bytes).min(bytes.len());
        let mut blob = Vec::with_capacity(8 + (end - start));
        blob.extend_from_slice(&version.to_le_bytes());
        blob.extend_from_slice(&(ci as u32).to_le_bytes());
        blob.extend_from_slice(&bytes[start..end]);
        out.push(BroadcastUpdate {
            addr: osc_contract::STATE_DEBUG_SPEAKER_GAINTABLE_CHUNK.to_string(),
            value: BroadcastValue::Blob(blob),
        });
    }
    out
}

/// Any OSC numeric argument, as `f64`.
///
/// OSC has four numeric tags — `i`, `h`, `f`, `d` — and the *sender* picks one,
/// not the receiver: Studio's sliders send `f`, a scripted client sends `i` for
/// the same control, and most Python bindings turn `1.0` into `d`. Which tag
/// arrived says nothing about what was meant, so the parsers below read the
/// value and treat the tag as a transport detail.
///
/// This is the one place that decides what counts as a number. Handlers used to
/// answer that question inline and disagreed with each other, so whether a
/// control accepted your message depended on which address you sent it to — and
/// a rejected message was dropped in silence, with no error and no log.
fn numeric(arg: &OscType) -> Option<f64> {
    match arg {
        OscType::Int(i) => Some(*i as f64),
        OscType::Long(l) => Some(*l as f64),
        OscType::Float(f) => Some(*f as f64),
        OscType::Double(d) => Some(*d),
        _ => None,
    }
}

/// A boolean argument: the `T`/`F` tags, or any number read as zero/non-zero.
pub fn parse_bool_arg(arg: Option<&OscType>) -> Option<bool> {
    match arg? {
        OscType::Bool(b) => Some(*b),
        other => numeric(other).map(|v| v != 0.0),
    }
}

pub fn parse_positive_u32_arg(arg: Option<&OscType>) -> Option<u32> {
    numeric(arg?).filter(|v| *v > 0.0).map(|v| v as u32)
}

pub fn parse_nonnegative_u32_arg(arg: Option<&OscType>) -> Option<u32> {
    numeric(arg?).filter(|v| *v >= 0.0).map(|v| v as u32)
}

pub fn parse_positive_f32_arg(arg: Option<&OscType>) -> Option<f32> {
    numeric(arg?).filter(|v| *v > 0.0).map(|v| v as f32)
}

pub fn parse_nonnegative_f32_arg(arg: Option<&OscType>) -> Option<f32> {
    numeric(arg?).filter(|v| *v >= 0.0).map(|v| v as f32)
}

pub fn parse_f32_arg(arg: Option<&OscType>) -> Option<f32> {
    numeric(arg?).map(|v| v as f32)
}

/// A plugin parameter value from an OSC argument, as sent: a number, a bool
/// or a string. A non-finite number is refused; the store reads the rest in
/// the parameter's declared type.
pub fn parse_param_value(arg: &OscType) -> Option<renderer::backend_params::ParamValue> {
    use renderer::backend_params::ParamValue;
    match arg {
        OscType::Float(f) => f.is_finite().then_some(ParamValue::Float(*f)),
        OscType::Double(d) => d.is_finite().then_some(ParamValue::Float(*d as f32)),
        OscType::Int(i) => Some(ParamValue::Int(*i as i64)),
        OscType::Long(i) => Some(ParamValue::Int(*i)),
        OscType::Bool(b) => Some(ParamValue::Bool(*b)),
        OscType::String(s) => Some(ParamValue::Text(s.clone())),
        _ => None,
    }
}

pub fn parse_string_arg(arg: Option<&OscType>) -> Option<String> {
    match arg {
        Some(OscType::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

pub fn parse_input_layout_arg(
    arg: Option<&OscType>,
) -> Option<renderer::speaker_layout::SpeakerLayout> {
    let raw = parse_string_arg(arg)?;
    serde_yaml_ng::from_str::<renderer::speaker_layout::SpeakerLayout>(&raw).ok()
}

fn remap_live_speakers_remove(
    speakers: &mut std::collections::HashMap<usize, renderer::live_params::SpeakerLiveParams>,
    remove_idx: usize,
) {
    let mut next = std::collections::HashMap::new();
    for (idx, params) in speakers.drain() {
        if idx == remove_idx {
            continue;
        }
        let mapped = if idx > remove_idx { idx - 1 } else { idx };
        next.insert(mapped, params);
    }
    *speakers = next;
}

pub fn parse_json_string_arg<T: for<'de> Deserialize<'de>>(arg: Option<&OscType>) -> Option<T> {
    let OscType::String(value) = arg? else {
        return None;
    };
    serde_json::from_str(value).ok()
}

// build_audio_state_json / build_input_state_json / push_audio_domain_broadcasts
// / push_input_domain_broadcasts moved to the `host_audio` crate.

fn remap_live_speakers_move(
    speakers: &mut std::collections::HashMap<usize, renderer::live_params::SpeakerLiveParams>,
    from: usize,
    to: usize,
) {
    if from == to {
        return;
    }
    let moved = speakers.remove(&from);
    let mut next = std::collections::HashMap::new();
    for (idx, params) in speakers.drain() {
        let mapped = if from < to {
            if idx > from && idx <= to {
                idx - 1
            } else {
                idx
            }
        } else if idx >= to && idx < from {
            idx + 1
        } else {
            idx
        };
        next.insert(mapped, params);
    }
    if let Some(params) = moved {
        next.insert(to, params);
    }
    *speakers = next;
}

fn normalize_coord_mode(mode: Option<&str>) -> &'static str {
    if mode.is_some_and(|value| value.eq_ignore_ascii_case("cartesian")) {
        "cartesian"
    } else {
        "polar"
    }
}

fn apply_layout_speaker_patch(
    speaker: &mut renderer::speaker_layout::Speaker,
    patch: &LayoutSpeakerPatch,
) -> bool {
    let mut changed = false;
    if let Some(name) = patch
        .name
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        if speaker.name != name {
            speaker.name = name.to_string();
            changed = true;
        }
    }
    if let Some(spatialize) = patch.spatialize {
        if speaker.spatialize != spatialize {
            speaker.spatialize = spatialize;
            changed = true;
        }
    }
    if let Some(freq_low) = patch.freq_low {
        let next = freq_low.filter(|value| *value > 0.0);
        if speaker.freq_low != next {
            speaker.freq_low = next;
            changed = true;
        }
    }
    if let Some(freq_high) = patch.freq_high {
        let next = freq_high.filter(|value| *value > 0.0);
        if speaker.freq_high != next {
            speaker.freq_high = next;
            changed = true;
        }
    }
    if let Some(coord_mode) = patch.coord_mode.as_deref() {
        let normalized = normalize_coord_mode(Some(coord_mode)).to_string();
        if speaker.coord_mode != normalized {
            speaker.coord_mode = normalized;
            changed = true;
        }
    }

    // A speaker carries both cartesian (x/y/z) and polar (azimuth/elevation/distance)
    // representations. A patch may legitimately contain only one, but some clients
    // send both (typically the cartesian as authoritative + polar as an
    // already-derived snapshot whose convention may not match ours). When both
    // blocks are present, honour `coord_mode` and ignore the other block — never
    // apply both, otherwise the second one silently overwrites the first.
    let has_cartesian = patch.x.is_some() || patch.y.is_some() || patch.z.is_some();
    let has_polar =
        patch.azimuth.is_some() || patch.elevation.is_some() || patch.distance.is_some();
    let coord_mode = speaker.coord_mode.as_str();
    let use_cartesian = has_cartesian && (!has_polar || coord_mode == "cartesian");
    let use_polar = has_polar && (!has_cartesian || coord_mode == "polar");

    if use_cartesian {
        let x = patch.x.unwrap_or(speaker.x).clamp(-1.0, 1.0);
        let y = patch.y.unwrap_or(speaker.y).clamp(-1.0, 1.0);
        let z = patch.z.unwrap_or(speaker.z).clamp(-1.0, 1.0);
        let (azimuth, elevation, distance) = geometry::hydrate_from_cartesian(x, y, z);
        if speaker.x != x
            || speaker.y != y
            || speaker.z != z
            || speaker.azimuth != azimuth
            || speaker.elevation != elevation
            || speaker.distance != distance
        {
            speaker.x = x;
            speaker.y = y;
            speaker.z = z;
            speaker.azimuth = azimuth;
            speaker.elevation = elevation;
            speaker.distance = distance;
            changed = true;
        }
    } else if use_polar {
        let azimuth = patch
            .azimuth
            .unwrap_or(speaker.azimuth)
            .clamp(-180.0, 180.0);
        let elevation = patch
            .elevation
            .unwrap_or(speaker.elevation)
            .clamp(-90.0, 90.0);
        let distance = patch.distance.unwrap_or(speaker.distance).max(0.01);
        let (x, y, z) = geometry::hydrate_from_spherical(azimuth, elevation, distance);
        if speaker.azimuth != azimuth
            || speaker.elevation != elevation
            || speaker.distance != distance
            || speaker.x != x
            || speaker.y != y
            || speaker.z != z
        {
            speaker.azimuth = azimuth;
            speaker.elevation = elevation;
            speaker.distance = distance;
            speaker.x = x;
            speaker.y = y;
            speaker.z = z;
            changed = true;
        }
    }
    changed
}

fn build_layout_speaker_from_patch(
    patch: LayoutAddSpeakerPatch,
    default_name: String,
) -> renderer::speaker_layout::Speaker {
    let name = patch
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_name.as_str())
        .to_string();
    let spatialize = patch.spatialize.unwrap_or(true);
    let delay_ms = patch.delay_ms.unwrap_or(0.0).max(0.0);
    // Bootstrap with the polar form (defaults are well-defined for it). The
    // coord_mode + cart/polar block selection below decides which representation
    // wins if both are present in the patch — same rule as apply_layout_speaker_patch.
    let mut speaker = renderer::speaker_layout::Speaker::from_polar(
        name,
        patch.azimuth.unwrap_or(0.0).clamp(-180.0, 180.0),
        patch.elevation.unwrap_or(0.0).clamp(-90.0, 90.0),
        patch.distance.unwrap_or(1.0).max(0.01),
        spatialize,
        delay_ms,
    );
    if let Some(freq_low) = patch.freq_low {
        speaker.freq_low = freq_low.filter(|value| *value > 0.0);
    }
    if let Some(freq_high) = patch.freq_high {
        speaker.freq_high = freq_high.filter(|value| *value > 0.0);
    }
    if let Some(gain_db) = patch.gain_db.filter(|value| value.is_finite()) {
        // Under the ceiling every gain path shares; the layout's dB is
        // clamped into it, as the rest of a layout patch is.
        speaker.gain_db = gain_db.clamp(
            renderer::live_params::SPEAKER_GAIN_FLOOR_DB,
            renderer::live_params::MAX_GAIN_DB,
        );
    }
    speaker.correction_filter = patch
        .correction_filter
        .filter(|path| !path.trim().is_empty());
    if patch.coord_mode.as_deref().is_some() {
        speaker.coord_mode = normalize_coord_mode(patch.coord_mode.as_deref()).to_string();
    }

    let has_cartesian = patch.x.is_some() || patch.y.is_some() || patch.z.is_some();
    let has_polar =
        patch.azimuth.is_some() || patch.elevation.is_some() || patch.distance.is_some();
    let coord_mode = speaker.coord_mode.as_str();
    let use_cartesian = has_cartesian && (!has_polar || coord_mode == "cartesian");

    if use_cartesian {
        let x = patch.x.unwrap_or(speaker.x).clamp(-1.0, 1.0);
        let y = patch.y.unwrap_or(speaker.y).clamp(-1.0, 1.0);
        let z = patch.z.unwrap_or(speaker.z).clamp(-1.0, 1.0);
        let (azimuth, elevation, distance) = geometry::hydrate_from_cartesian(x, y, z);
        speaker.x = x;
        speaker.y = y;
        speaker.z = z;
        speaker.azimuth = azimuth;
        speaker.elevation = elevation;
        speaker.distance = distance;
    }
    // Polar branch: from_polar already initialised x/y/z from polar — nothing to do.
    speaker
}

pub fn apply_simple_osc_control(
    msg: &OscMessage,
    ctx: &RuntimeControlContext,
) -> Option<ControlEffects> {
    command_table::find(SIMPLE_CONTROL_COMMANDS, &msg.addr).and_then(|run| run(msg, ctx))
}

/// A handler of [`SIMPLE_CONTROL_COMMANDS`]; `None` passes the message on
/// (to the host).
pub type SimpleHandler = fn(&OscMessage, &RuntimeControlContext) -> Option<ControlEffects>;

/// The core's control addresses that are not live options (see
/// `command_table`). `metering/rate_hz` and `diag/rate_hz` are
/// `live_control`'s, against `RendererControl`.
pub static SIMPLE_CONTROL_COMMANDS: &[Command<SimpleHandler>] = &[
    Command::exact(osc_contract::CONTROL_CONFIG_LAYOUT, config_layout),
    Command::exact(
        osc_contract::CONTROL_CONFIG_LAYOUT_APPLY,
        config_layout_apply,
    ),
    Command::exact(osc_contract::CONTROL_CONFIG_SPEAKERS, config_speakers),
    Command::exact(osc_contract::CONTROL_SPEAKER_TEST, speaker_test),
    Command::exact(osc_contract::CONTROL_OBJECT_TEST, object_test),
    Command::exact(
        osc_contract::CONTROL_OBJECT_TEST_ROTATION,
        object_test_rotation,
    ),
    Command::exact(osc_contract::CONTROL_OBJECT_TEST_CLIP, object_test_clip),
    Command::exact(
        osc_contract::CONTROL_SPEAKER_TEST_IDLE_FEED,
        speaker_test_idle_feed,
    ),
    Command::exact(osc_contract::CONTROL_BINAURAL_EAR_GAIN, binaural_ear_gain),
    Command::exact(osc_contract::CONTROL_BINAURAL_EAR_MUTE, binaural_ear_mute),
    Command::exact(osc_contract::CONTROL_HEAD_ORIENTATION, head_orientation),
    Command::exact(osc_contract::CONTROL_HEAD_QUAT, head_quat),
    Command::exact(osc_contract::CONTROL_HEAD_CALIBRATE, head_calibrate),
    Command::exact(osc_contract::CONTROL_HEAD_RECENTER, head_recenter),
    Command::exact(osc_contract::CONTROL_BACKEND_PARAM, backend_param),
    Command::exact(
        osc_contract::CONTROL_RENDER_EVALUATION_MODE_FROM_FILE,
        render_evaluation_mode_from_file,
    ),
    Command::exact(osc_contract::CONTROL_LAYOUT_RADIUS_M, layout_radius_m),
    Command::exact(
        osc_contract::CONTROL_SPREAD_FROM_DISTANCE,
        spread_from_distance,
    ),
    Command::exact(
        osc_contract::CONTROL_SPREAD_SIZE_TO_SPREAD_MODE,
        spread_size_to_spread_mode,
    ),
    Command::exact(osc_contract::CONTROL_SPREAD_MIN, spread_min),
    Command::exact(osc_contract::CONTROL_SPREAD_MAX, spread_max),
    Command::exact(
        osc_contract::CONTROL_SPREAD_DISTANCE_RANGE,
        spread_distance_range,
    ),
    Command::exact(
        osc_contract::CONTROL_SPREAD_DISTANCE_CURVE,
        spread_distance_curve,
    ),
    Command::prefix(osc_contract::CONTROL_HYBRID_PREFIX, hybrid),
    Command::exact(osc_contract::CONTROL_SOURCE_BOUNDS, source_bounds),
    Command::exact(
        osc_contract::CONTROL_MUTE_STATIC_OBJECTS,
        mute_static_objects,
    ),
    Command::prefix(osc_contract::CONTROL_OBJECT_PREFIX, object),
];

// VBAP spread tuning is a generic backend param now (baked into the backend
// at build, keyed by backend id "vbap"). These dedicated addresses are kept
// as thin aliases over `set_backend_param` so existing OSC clients keep
// working; the canonical path is `/omniphony/control/backend/param`. All of
// them trigger a topology rebuild (the values are baked, not per-request).
macro_rules! spread_param_with_recompute {
    ($name:ident, $key:literal) => {
        fn $name(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
            let mut effects = ControlEffects::default();
            if let Some(value) = parse_f32_arg(msg.args.first()) {
                ctx.renderer.set_backend_param(
                    "vbap",
                    $key,
                    renderer::backend_params::ParamValue::Float(value),
                );
                effects.mark_dirty = true;
                effects.trigger_layout_recompute = true;
            }
            Some(effects)
        }
    };
}

spread_param_with_recompute!(spread_min, "spread_min");
spread_param_with_recompute!(spread_max, "spread_max");
spread_param_with_recompute!(spread_distance_range, "spread_distance_range");
spread_param_with_recompute!(spread_distance_curve, "spread_distance_curve");

/// The hybrid curve: a point list, kept out of the registry. The legs,
/// smoothing and metric under the same prefix are registry aliases, handled
/// before this table; any other tail is consumed and ignored.
fn hybrid(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let rest = msg.addr.strip_prefix(osc_contract::CONTROL_HYBRID_PREFIX)?;
    let mut live = ctx.renderer.live.write();
    let mut changed = false;
    match rest {
        "curve" => {
            // Flat list of (x, y) pairs: x0, y0, x1, y1, …
            let mut values: Vec<f32> = Vec::with_capacity(msg.args.len());
            let mut valid = true;
            for arg in &msg.args {
                match parse_f32_arg(Some(arg)) {
                    Some(v) => values.push(v),
                    None => {
                        valid = false;
                        break;
                    }
                }
            }
            if valid && values.len() >= 4 && values.len() % 2 == 0 {
                live.hybrid.curve = values
                    .chunks_exact(2)
                    .map(|pair| [pair[0].clamp(0.0, 1.0), pair[1].clamp(0.0, 1.0)])
                    .collect();
                changed = true;
                effects.log_message = Some(format!(
                    "OSC: hybrid/curve -> {} points",
                    live.hybrid.curve.len()
                ));
            }
        }
        _ => {}
    }

    if changed {
        effects.mark_dirty = true;
        effects.trigger_layout_recompute = true;
    }
    Some(effects)
}

/// The highest object index a control may name, plus one: above every
/// stream's object count, so a mute set before its object appears is kept,
/// while a sender cannot make the live map grow without bound.
pub const MAX_OBJECT_INDEX: usize = 4096;

/// `object/<index>/mute`; any other tail passes on.
fn object(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let rest = msg.addr.strip_prefix(osc_contract::CONTROL_OBJECT_PREFIX)?;
    if let Some(idx_str) = rest.strip_suffix("/mute") {
        if let Ok(idx) = idx_str.parse::<usize>().map_err(|_| ()).and_then(|idx| {
            if idx < MAX_OBJECT_INDEX {
                Ok(idx)
            } else {
                Err(())
            }
        }) {
            if let Some(muted) = parse_bool_arg(msg.args.first()) {
                // Unmuting an object nothing was set for changes nothing: no
                // entry and no render update (the state is still published,
                // for a client that thought otherwise).
                let stored = {
                    let mut live = ctx.renderer.live.write();
                    let stored = muted || live.objects.contains_key(&idx);
                    if stored {
                        live.objects.entry(idx).or_default().muted = muted;
                    }
                    stored
                };
                if stored {
                    ctx.renderer.mark_object_params_dirty();
                }
                // Transient, like a speaker mute: its own state address
                // publishes it, and no Save is for it.
                effects.broadcasts.push(BroadcastUpdate {
                    addr: format!("/omniphony/state/object/{}/mute", idx),
                    value: BroadcastValue::Int(if muted { 1 } else { 0 }),
                });
                effects.log_message = Some(format!("OSC: object[{}] mute → {}", idx, muted));
            }
        }
        return Some(effects);
    }
    None
}

/// `[enabled, x_min, x_max, y_min, y_max, z_min, z_max]`: the box a source
/// must sit in to be heard. Transient, like a mute: its own state address
/// publishes it (a drag sends a burst, so no bundle per write) and no Save is
/// for it.
fn source_bounds(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let enabled = parse_bool_arg(msg.args.first());
    let side = |i: usize| parse_f32_arg(msg.args.get(i));
    let (Some(enabled), Some(x0), Some(x1), Some(y0), Some(y1), Some(z0), Some(z1)) = (
        enabled,
        side(1),
        side(2),
        side(3),
        side(4),
        side(5),
        side(6),
    ) else {
        return Some(ControlEffects::rejected(
            "source_bounds takes enabled, x_min, x_max, y_min, y_max, z_min, z_max",
        ));
    };
    let bounds = renderer::live_params::SourceBounds::new(enabled, [x0, y0, z0], [x1, y1, z1]);
    ctx.renderer.live.write().source_bounds = bounds;
    let mut effects = ControlEffects::transient(Notify::DirtyOnly);
    effects.broadcasts.push(BroadcastUpdate {
        addr: osc_contract::STATE_SOURCE_BOUNDS.to_string(),
        value: BroadcastValue::Args(source_bounds_args(&bounds)),
    });
    effects.log_message = Some(format!(
        "OSC: source_bounds -> {} x[{}, {}] y[{}, {}] z[{}, {}]",
        if bounds.enabled { "on" } else { "off" },
        bounds.min[0],
        bounds.max[0],
        bounds.min[1],
        bounds.max[1],
        bounds.min[2],
        bounds.max[2],
    ));
    Some(effects)
}

/// `[on, hold_ms]`: "mute static objects" — only what moves is heard: the
/// bed and every object at rest are muted. `hold_ms`, how long an object still
/// moves after the end of its last move, is clamped to 40 ms – 5 s; left out,
/// it keeps its value. Transient, like a mute: its own state address publishes
/// it and no Save is for it.
fn mute_static_objects(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let Some(on) = parse_bool_arg(msg.args.first()) else {
        return Some(ControlEffects::rejected(
            "mute_static_objects takes on (0|1), then hold_ms",
        ));
    };
    // A hold left out keeps its value; one given must be a finite number,
    // or nothing changes (the switch included).
    let hold_ms = match msg.args.get(1) {
        None => None,
        Some(arg) => match parse_f32_arg(Some(arg)).filter(|ms| ms.is_finite()) {
            Some(ms) => Some(ms),
            None => {
                return Some(ControlEffects::rejected(
                    "mute_static_objects: hold_ms must be a finite number",
                ));
            }
        },
    };
    let mute = {
        let mut live = ctx.renderer.live.write();
        let hold_secs = hold_ms.map_or(live.static_objects.hold_secs, |ms| ms / 1000.0);
        live.static_objects = renderer::live_params::StaticObjectMute::new(on, hold_secs);
        live.static_objects
    };
    let mut effects = ControlEffects::transient(Notify::DirtyOnly);
    effects.broadcasts.push(BroadcastUpdate {
        addr: osc_contract::STATE_MUTE_STATIC_OBJECTS.to_string(),
        value: BroadcastValue::Args(mute_static_objects_args(&mute)),
    });
    effects.log_message = Some(format!(
        "OSC: mute_static_objects -> {}, hold {} ms",
        if mute.enabled { "on" } else { "off" },
        mute.hold_secs * 1000.0
    ));
    Some(effects)
}

/// The arguments of `/state/mute_static_objects`: the control's, as clamped.
pub fn mute_static_objects_args(mute: &renderer::live_params::StaticObjectMute) -> Vec<OscType> {
    vec![
        OscType::Int(i32::from(mute.enabled)),
        OscType::Float(mute.hold_secs * 1000.0),
    ]
}

/// The arguments of `/state/source_bounds`: the control's, as clamped.
pub fn source_bounds_args(bounds: &renderer::live_params::SourceBounds) -> Vec<OscType> {
    vec![
        OscType::Int(i32::from(bounds.enabled)),
        OscType::Float(bounds.min[0]),
        OscType::Float(bounds.max[0]),
        OscType::Float(bounds.min[1]),
        OscType::Float(bounds.max[1]),
        OscType::Float(bounds.min[2]),
        OscType::Float(bounds.max[2]),
    ]
}

/// Gain-table chunking at both sizes (#680, step 3).
#[cfg(test)]
mod master_gain_tests {
    use super::*;

    /// A master gain is taken up to +12 dB, and refused past it, negative or
    /// not a number; a refused value leaves the gain as it was.
    #[test]
    fn the_master_gain_is_bounded() {
        let control = crate::test_support::fixture_control();
        assert_eq!(set_master_gain(&control, 0.5), Some(0.5));
        assert_eq!(
            set_master_gain(&control, MAX_LINEAR_GAIN),
            Some(MAX_LINEAR_GAIN)
        );
        for refused in [
            MAX_LINEAR_GAIN + 0.01,
            1000.0,
            -0.1,
            f32::NAN,
            f32::INFINITY,
        ] {
            assert_eq!(set_master_gain(&control, refused), None, "{refused}");
        }
        assert_eq!(control.live.read().master_gain, MAX_LINEAR_GAIN);
    }
}

#[cfg(test)]
mod gaintable_chunk_tests {
    use super::*;

    fn chunks(updates: &[BroadcastUpdate]) -> Vec<(u32, Vec<u8>)> {
        updates
            .iter()
            .filter_map(|u| match &u.value {
                BroadcastValue::Blob(blob) => Some((
                    u32::from_le_bytes(blob[4..8].try_into().unwrap()),
                    blob[8..].to_vec(),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_table_chunks_back_to_itself_at_either_size() {
        let table: Vec<u8> = (0..(3 << 19)).map(|i| (i * 7 % 251) as u8).collect();
        for (size, count) in [
            (GAINTABLE_CHUNK_BYTES, 1536),
            (GAINTABLE_STREAM_CHUNK_BYTES, 3),
        ] {
            let updates = gaintable_chunk_broadcasts(&table, None, size);
            let BroadcastValue::String(meta) = &updates[0].value else {
                panic!("meta first")
            };
            let meta: serde_json::Value = serde_json::from_str(meta).unwrap();
            assert_eq!(meta["chunk_count"], count);
            assert_eq!(meta["chunk_bytes"], size);
            let chunks = chunks(&updates);
            assert_eq!(chunks.len(), count);
            let joined: Vec<u8> = chunks.into_iter().flat_map(|(_, bytes)| bytes).collect();
            assert_eq!(joined, table);
        }
    }

    /// A NACK is answered with the chunks of the same chunking.
    #[test]
    fn a_nack_resends_the_chunks_of_that_size() {
        let table = vec![9u8; GAINTABLE_STREAM_CHUNK_BYTES * 2 + 10];
        let version = gaintable_version(&table);
        let resent = chunks(&gaintable_chunk_broadcasts(
            &table,
            Some((version, vec![2])),
            GAINTABLE_STREAM_CHUNK_BYTES,
        ));
        assert_eq!(resent, [(2, vec![9u8; 10])]);
    }
}

#[cfg(test)]
mod freq_cutoff_clear_tests {
    use super::*;

    fn speaker_patch(json: &str) -> LayoutSpeakerPatch {
        serde_json::from_str(json).expect("valid LayoutSpeakerPatch")
    }

    /// The editor sends `freqLow: null` to remove a cutoff; an unrelated edit
    /// omits the field entirely. These must be distinguishable, which plain
    /// `Option<Option<f32>>` + `#[serde(default)]` was not (`null` collapsed to
    /// the outer `None`, so a clear was silently dropped).
    #[test]
    fn double_option_distinguishes_absent_null_and_value() {
        // Absent → leave untouched.
        assert_eq!(speaker_patch(r#"{"id":0}"#).freq_low, None);
        // Explicit null → clear the cutoff.
        assert_eq!(
            speaker_patch(r#"{"id":0,"freqLow":null}"#).freq_low,
            Some(None)
        );
        // A value → set the cutoff.
        assert_eq!(
            speaker_patch(r#"{"id":0,"freqLow":80.0}"#).freq_low,
            Some(Some(80.0))
        );
        // freq_high follows the same rule.
        assert_eq!(
            speaker_patch(r#"{"id":0,"freqHigh":null}"#).freq_high,
            Some(None)
        );
    }

    #[test]
    fn explicit_null_clears_an_existing_cutoff() {
        let mut speaker =
            renderer::speaker_layout::Speaker::from_polar("FL", 30.0, 0.0, 1.0, true, 0.0)
                .with_freq_low(120.0)
                .with_freq_high(18_000.0);
        assert_eq!(speaker.freq_low, Some(120.0));

        let changed =
            apply_layout_speaker_patch(&mut speaker, &speaker_patch(r#"{"id":0,"freqLow":null}"#));
        assert!(changed, "clearing a set cutoff is a change");
        assert_eq!(
            speaker.freq_low, None,
            "explicit null must blank the cutoff"
        );
        // freq_high was absent from the patch → left untouched.
        assert_eq!(speaker.freq_high, Some(18_000.0));
    }

    #[test]
    fn absent_cutoff_field_leaves_value_untouched() {
        let mut speaker =
            renderer::speaker_layout::Speaker::from_polar("FL", 30.0, 0.0, 1.0, true, 0.0)
                .with_freq_low(120.0);
        apply_layout_speaker_patch(
            &mut speaker,
            &speaker_patch(r#"{"id":0,"spatialize":true}"#),
        );
        assert_eq!(speaker.freq_low, Some(120.0));
    }

    /// Every OSC numeric tag must reach the same value.
    ///
    /// The sender picks the tag: Studio sends `f`, a scripted client sends `i`,
    /// most Python bindings turn `1.0` into `d`. Before these parsers agreed,
    /// which of those a control accepted depended on the address you sent it
    /// to, and the ones it did not accept were dropped without a word.
    #[test]
    fn every_numeric_tag_parses_to_the_same_value() {
        let tags = [
            OscType::Int(3),
            OscType::Long(3),
            OscType::Float(3.0),
            OscType::Double(3.0),
        ];
        for tag in &tags {
            assert_eq!(parse_f32_arg(Some(tag)), Some(3.0), "{tag:?}");
            assert_eq!(parse_positive_f32_arg(Some(tag)), Some(3.0), "{tag:?}");
            assert_eq!(parse_nonnegative_f32_arg(Some(tag)), Some(3.0), "{tag:?}");
            assert_eq!(parse_positive_u32_arg(Some(tag)), Some(3), "{tag:?}");
            assert_eq!(parse_nonnegative_u32_arg(Some(tag)), Some(3), "{tag:?}");
            assert_eq!(parse_bool_arg(Some(tag)), Some(true), "{tag:?}");
        }
    }

    /// A `T`/`F` argument is the natural way to send a toggle, and it used to
    /// work on some addresses and be silently ignored on others.
    #[test]
    fn bool_tags_and_numbers_both_read_as_booleans() {
        assert_eq!(parse_bool_arg(Some(&OscType::Bool(true))), Some(true));
        assert_eq!(parse_bool_arg(Some(&OscType::Bool(false))), Some(false));
        for zero in [
            OscType::Int(0),
            OscType::Long(0),
            OscType::Float(0.0),
            OscType::Double(0.0),
        ] {
            assert_eq!(parse_bool_arg(Some(&zero)), Some(false), "{zero:?}");
        }
        assert_eq!(parse_bool_arg(Some(&OscType::Float(-1.0))), Some(true));
    }

    /// Widening must not have swallowed the sign filters.
    #[test]
    fn sign_filters_still_reject_out_of_range_values() {
        for negative in [OscType::Int(-1), OscType::Double(-0.5)] {
            assert_eq!(
                parse_positive_u32_arg(Some(&negative)),
                None,
                "{negative:?}"
            );
            assert_eq!(
                parse_positive_f32_arg(Some(&negative)),
                None,
                "{negative:?}"
            );
            assert_eq!(
                parse_nonnegative_u32_arg(Some(&negative)),
                None,
                "{negative:?}"
            );
        }
        assert_eq!(parse_positive_u32_arg(Some(&OscType::Int(0))), None);
        assert_eq!(parse_nonnegative_u32_arg(Some(&OscType::Int(0))), Some(0));
        // NaN is not a value any of these should accept.
        assert_eq!(
            parse_positive_f32_arg(Some(&OscType::Float(f32::NAN))),
            None
        );
        assert_eq!(
            parse_nonnegative_f32_arg(Some(&OscType::Float(f32::NAN))),
            None
        );
    }

    /// Widening the numeric tags must not turn non-numbers into numbers.
    #[test]
    fn non_numeric_arguments_are_still_rejected() {
        for junk in [
            OscType::String("7".to_string()),
            OscType::Blob(vec![1, 2, 3]),
            OscType::Nil,
            OscType::Char('7'),
        ] {
            assert_eq!(parse_f32_arg(Some(&junk)), None, "{junk:?}");
            assert_eq!(parse_bool_arg(Some(&junk)), None, "{junk:?}");
            assert_eq!(parse_positive_u32_arg(Some(&junk)), None, "{junk:?}");
        }
        assert_eq!(parse_f32_arg(None), None);
        assert_eq!(parse_bool_arg(None), None);
    }
}

/// What a write does to the Save button (docs/persistence-policy.md).
#[cfg(test)]
mod persistence_class_tests {
    use super::*;

    fn apply(addr: &str, args: Vec<OscType>) -> (ControlEffects, RuntimeControlContext) {
        let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
        let msg = OscMessage {
            addr: addr.to_string(),
            args,
        };
        let effects = apply_simple_osc_control(&msg, &ctx).expect("handled");
        (effects, ctx)
    }

    /// Mutes and a manual head pose are listening gestures: published to
    /// every client, never saved, so they must not light the Save button.
    #[test]
    fn transient_writes_leave_the_config_clean() {
        let (effects, ctx) = apply(
            osc_contract::CONTROL_CONFIG_SPEAKERS,
            vec![OscType::String(
                r#"{"speakerEdits":[{"id":0,"muted":true}]}"#.into(),
            )],
        );
        assert!(!effects.mark_dirty, "speaker mute");
        assert!(effects.publish_only, "speaker mute is still published");
        assert!(ctx.renderer.live.read().speakers[&0].muted);

        let (effects, _) = apply(
            osc_contract::CONTROL_HEAD_ORIENTATION,
            vec![
                OscType::Float(30.0),
                OscType::Float(0.0),
                OscType::Float(0.0),
            ],
        );
        assert!(!effects.mark_dirty, "head orientation");
        assert!(effects.publish_only);

        let (effects, ctx) = apply(
            &format!("{}3/mute", osc_contract::CONTROL_OBJECT_PREFIX),
            vec![OscType::Int(1)],
        );
        assert!(!effects.mark_dirty, "object mute");
        assert_eq!(
            effects.broadcasts.len(),
            1,
            "object mute is still published"
        );
        assert!(ctx.renderer.live.read().objects[&3].muted);

        let (effects, ctx) = apply(
            osc_contract::CONTROL_SOURCE_BOUNDS,
            vec![
                OscType::Int(1),
                OscType::Float(0.5),
                OscType::Float(-0.5),
                OscType::Float(-1.0),
                OscType::Float(1.0),
                OscType::Float(0.0),
                OscType::Float(2.0),
            ],
        );
        assert!(!effects.mark_dirty, "source bounds");
        assert!(effects.publish_only, "source bounds are still published");
        let bounds = ctx.renderer.live.read().source_bounds;
        assert!(bounds.enabled);
        assert_eq!(bounds.min, [-0.5, -1.0, 0.0], "ordered and clamped");
        assert_eq!(bounds.max, [0.5, 1.0, 1.0]);
        let echoed = &effects.broadcasts[0];
        assert_eq!(echoed.addr, osc_contract::STATE_SOURCE_BOUNDS);
        match &echoed.value {
            BroadcastValue::Args(args) => assert_eq!(*args, source_bounds_args(&bounds)),
            other => panic!("source bounds echoed as {other:?}"),
        }
    }

    /// "Mute static objects" is transient: published, echoed with its hold as
    /// clamped, never dirtying; a hold left out keeps its value.
    #[test]
    fn mute_static_objects_is_transient_and_echoed() {
        let (effects, ctx) = apply(
            osc_contract::CONTROL_MUTE_STATIC_OBJECTS,
            vec![OscType::Int(1), OscType::Float(10.0)],
        );
        assert!(!effects.mark_dirty);
        assert!(effects.publish_only, "it is still published");
        let mute = ctx.renderer.live.read().static_objects;
        assert!(mute.enabled);
        assert_eq!(mute.hold_secs, 0.04, "clamped to its shortest");
        let echoed = &effects.broadcasts[0];
        assert_eq!(echoed.addr, osc_contract::STATE_MUTE_STATIC_OBJECTS);
        match &echoed.value {
            BroadcastValue::Args(args) => assert_eq!(*args, mute_static_objects_args(&mute)),
            other => panic!("echoed as {other:?}"),
        }

        let (_, ctx) = apply(
            osc_contract::CONTROL_MUTE_STATIC_OBJECTS,
            vec![OscType::Int(0)],
        );
        let mute = ctx.renderer.live.read().static_objects;
        assert!(!mute.enabled);
        assert_eq!(
            mute.hold_secs,
            renderer::live_params::StaticObjectMute::DEFAULT_HOLD_SECS,
            "a hold left out keeps its value"
        );

        let (effects, ctx) = apply(osc_contract::CONTROL_MUTE_STATIC_OBJECTS, vec![]);
        assert!(effects.rejected.is_some(), "it takes a value");
        assert!(!ctx.renderer.live.read().static_objects.enabled);
    }

    /// A hold that is given but is no finite number is refused whole: the
    /// switch and the hold keep their values.
    #[test]
    fn mute_static_objects_refuses_a_malformed_hold() {
        for hold in [
            OscType::String("junk".into()),
            OscType::Float(f32::NAN),
            OscType::Double(f64::INFINITY),
        ] {
            let (_, ctx) = apply(
                osc_contract::CONTROL_MUTE_STATIC_OBJECTS,
                vec![OscType::Int(1), OscType::Float(1200.0)],
            );
            let msg = OscMessage {
                addr: osc_contract::CONTROL_MUTE_STATIC_OBJECTS.to_string(),
                args: vec![OscType::Int(0), hold.clone()],
            };
            let effects = apply_simple_osc_control(&msg, &ctx).expect("handled");
            assert!(effects.rejected.is_some(), "{hold:?} is refused");
            assert!(effects.broadcasts.is_empty(), "{hold:?}: nothing echoed");
            let mute = ctx.renderer.live.read().static_objects;
            assert!(mute.enabled, "{hold:?}: the switch is unchanged");
            assert_eq!(mute.hold_secs, 1.2, "{hold:?}: the hold is unchanged");
        }
    }

    /// A speaker past the layout, an object index past any stream, or an
    /// unmute of an object nothing was set for: nothing is stored, so a
    /// sender cannot grow the live maps.
    #[test]
    fn controls_naming_nothing_store_nothing() {
        let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
        let send = |addr: &str, args: Vec<OscType>| {
            let msg = OscMessage {
                addr: addr.to_string(),
                args,
            };
            apply_simple_osc_control(&msg, &ctx).expect("handled")
        };
        let past = ctx.renderer.editable_layout().speakers.len();
        let effects = send(
            osc_contract::CONTROL_CONFIG_SPEAKERS,
            vec![OscType::String(format!(
                r#"{{"speakerEdits":[{{"id":{past},"muted":true,"delayMs":2.5}},{{"id":1000000,"delayMs":1.0}}]}}"#
            ))],
        );
        assert!(!effects.mark_dirty);
        assert!(ctx.renderer.live.read().speakers.is_empty());

        let mute = |idx: usize, on: i32| {
            send(
                &format!("{}{idx}/mute", osc_contract::CONTROL_OBJECT_PREFIX),
                vec![OscType::Int(on)],
            )
        };
        mute(MAX_OBJECT_INDEX, 1);
        mute(usize::MAX, 1);
        mute(7, 0);
        assert!(ctx.renderer.live.read().objects.is_empty());
        // One that may still appear is kept, and its unmute applies.
        mute(MAX_OBJECT_INDEX - 1, 1);
        mute(MAX_OBJECT_INDEX - 1, 0);
        assert!(!ctx.renderer.live.read().objects[&(MAX_OBJECT_INDEX - 1)].muted);
    }

    /// Source bounds missing a side are refused whole: nothing changes.
    #[test]
    fn source_bounds_need_every_side() {
        let (effects, ctx) = apply(
            osc_contract::CONTROL_SOURCE_BOUNDS,
            vec![OscType::Int(1), OscType::Float(0.0)],
        );
        assert!(effects.rejected.is_some());
        assert_eq!(
            ctx.renderer.live.read().source_bounds,
            renderer::live_params::SourceBounds::default()
        );
    }

    /// A delay in the same patch as a mute is a setting: the patch dirties.
    #[test]
    fn a_delay_next_to_a_mute_still_waits_for_save() {
        let (effects, _) = apply(
            osc_contract::CONTROL_CONFIG_SPEAKERS,
            vec![OscType::String(
                r#"{"speakerEdits":[{"id":0,"muted":true,"delayMs":2.5}]}"#.into(),
            )],
        );
        assert!(effects.mark_dirty);
    }

    /// A correction filter is a saved speaker setting applied live: the
    /// layout keeps the path for Save, the live filters follow it, `null`
    /// removes it, and moving the speaker carries its filter along.
    #[test]
    fn a_correction_filter_follows_its_speaker() {
        use renderer::output_correction::FilterSource;
        let (effects, ctx) = apply(
            osc_contract::CONTROL_CONFIG_SPEAKERS,
            vec![OscType::String(
                r#"{"speakerEdits":[{"id":1,"correctionFilter":"/f/one.wav"}]}"#.into(),
            )],
        );
        assert!(effects.mark_dirty);
        assert_eq!(
            ctx.renderer.editable_layout().speakers[1]
                .correction_filter
                .as_deref(),
            Some("/f/one.wav")
        );
        let one = Some(FilterSource::File("/f/one.wav".into()));
        assert_eq!(
            ctx.renderer.live.read().output_filters.source(1),
            one.as_ref()
        );

        let send = |addr: &str, json: &str| {
            let msg = OscMessage {
                addr: addr.to_string(),
                args: vec![OscType::String(json.into())],
            };
            apply_simple_osc_control(&msg, &ctx).expect("handled")
        };
        send(
            osc_contract::CONTROL_CONFIG_LAYOUT,
            r#"{"moveSpeaker":{"from":1,"to":0}}"#,
        );
        let live = ctx.renderer.live.read().output_filters.clone();
        assert_eq!((live.source(0), live.source(1)), (one.as_ref(), None));

        send(
            osc_contract::CONTROL_CONFIG_SPEAKERS,
            r#"{"speakerEdits":[{"id":0,"correctionFilter":null}]}"#,
        );
        assert!(!ctx.renderer.live.read().output_filters.any());
        assert_eq!(
            ctx.renderer.editable_layout().speakers[0].correction_filter,
            None
        );
    }

    /// An inline filter (a measurement client's upload, not saved yet) is
    /// laid over the layout by speaker name: layout edits rebuild the live
    /// filters from the layout, and must carry it with its speaker through
    /// a move, a removal of another speaker and a whole-layout replacement,
    /// never silently fall back to the file. Choosing a file for that
    /// speaker replaces it.
    #[test]
    fn an_inline_filter_follows_its_speaker_through_layout_edits() {
        use renderer::output_correction::{FilterSamples, FilterSource};
        let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
        let send = |addr: &str, json: &str| {
            let msg = OscMessage {
                addr: addr.to_string(),
                args: vec![OscType::String(json.into())],
            };
            apply_simple_osc_control(&msg, &ctx).expect("handled")
        };
        let names: Vec<String> = ctx
            .renderer
            .editable_layout()
            .speakers
            .iter()
            .map(|s| s.name.clone())
            .collect();
        // Speaker 2 names a file, and has a measured inline filter over it.
        send(
            osc_contract::CONTROL_CONFIG_SPEAKERS,
            r#"{"speakerEdits":[{"id":2,"correctionFilter":"/f/two.wav"}]}"#,
        );
        let samples = std::sync::Arc::new(
            FilterSamples::new(48_000, vec![0.5, 0.25, 0.125], 48_000).unwrap(),
        );
        {
            let mut live = ctx.renderer.live.write();
            let mut inline = (*live.inline_filters).clone();
            inline.insert(names[2].clone(), std::sync::Arc::clone(&samples));
            live.inline_filters = std::sync::Arc::new(inline);
        }
        refresh_output_filters(&ctx.renderer);
        let inline = Some(FilterSource::Samples(std::sync::Arc::clone(&samples)));
        let at = |index: usize| {
            ctx.renderer
                .live
                .read()
                .output_filters
                .source(index)
                .cloned()
        };
        assert_eq!(at(2), inline);

        send(
            osc_contract::CONTROL_CONFIG_LAYOUT,
            r#"{"moveSpeaker":{"from":2,"to":0}}"#,
        );
        assert_eq!((at(0), at(2)), (inline.clone(), None));
        send(
            osc_contract::CONTROL_CONFIG_LAYOUT,
            r#"{"removeSpeaker":1}"#,
        );
        assert_eq!(at(0), inline);

        // A wholesale replacement (the Studio's layout editor) keeps it on
        // the speaker of the same name, wherever it lands.
        let replaced = format!(
            r#"{{"replaceLayout":{{"speakers":[{{"name":"Other","azimuth":30}},{{"name":"{}","azimuth":-30,"correctionFilter":"/f/two.wav"}}]}}}}"#,
            names[2]
        );
        send(osc_contract::CONTROL_CONFIG_LAYOUT, &replaced);
        assert_eq!((at(0), at(1)), (None, inline.clone()));

        // A file chosen for the speaker (even the one it already names)
        // replaces the unsaved inline filter.
        let effects = send(
            osc_contract::CONTROL_CONFIG_SPEAKERS,
            r#"{"speakerEdits":[{"id":1,"correctionFilter":"/f/two.wav"}]}"#,
        );
        assert!(effects.mark_dirty);
        assert_eq!(at(1), Some(FilterSource::File("/f/two.wav".into())));
        assert!(ctx.renderer.live.read().inline_filters.is_empty());
    }

    /// A replaced layout seeds the live output gains from the speakers it
    /// carries, as a boot does.
    #[test]
    fn a_replaced_layout_seeds_its_speaker_gains() {
        let (_, ctx) = apply(
            osc_contract::CONTROL_CONFIG_LAYOUT,
            vec![OscType::String(
                r#"{"replaceLayout":{"speakers":[{"name":"L","azimuth":30,"gainDb":-6},{"name":"R","azimuth":-30}]}}"#
                    .into(),
            )],
        );
        let live = ctx.renderer.live.read();
        assert!((live.speakers[&0].gain - 0.501).abs() < 1e-3);
        assert!(!live.speakers.contains_key(&1), "unity needs no entry");
    }
}

fn config_layout(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let effects = ControlEffects::default();
    let patch = parse_json_string_arg::<LayoutConfigPatch>(msg.args.first());
    if let Some(patch) = patch {
        let mut changed = false;

        // Wholesale layout replacement must run first: it resets the whole
        // speaker set, so any add/remove/edit in the same message would apply
        // against the new layout (Studio never combines them, but the order
        // keeps the semantics well-defined).
        if let Some(replace) = patch.replace_layout {
            let new_speakers: Vec<renderer::speaker_layout::Speaker> = replace
                .speakers
                .into_iter()
                .enumerate()
                .map(|(idx, sp)| build_layout_speaker_from_patch(sp, format!("spk-{idx}")))
                .collect();
            // Per-speaker live params are keyed by position, so a wholesale
            // swap invalidates every entry: reseed them from the new
            // speakers' delays and gains.
            // (The live params are written after the layout's lock is
            // released, so the live write guard never nests with it.)
            let speakers = ctx.renderer.with_editable_layout(|layout| {
                if let Some(radius_m) = replace.radius_m {
                    layout.radius_m = radius_m.max(0.01);
                }
                layout.speakers = new_speakers;
                renderer::live_params::speaker_live_from_layout(layout)
            });
            ctx.renderer.live.write().speakers = speakers;
            ctx.renderer.mark_speaker_params_dirty();
            sync_output_filters(ctx);
            changed = true;
        }

        if let Some(radius_m) = patch.radius_m {
            let radius_m = radius_m.max(0.01);
            // The room's size, not the speakers: no edit of a stand-in
            // layout's own (see below).
            let _ = ctx.renderer.with_editable_layout(|layout| {
                if (layout.radius_m - radius_m).abs() > f32::EPSILON {
                    layout.radius_m = radius_m;
                    true
                } else {
                    false
                }
            });
        }

        if let Some(add_speaker) = patch.add_speaker {
            let idx = ctx.renderer.editable_layout().speakers.len();
            let speaker = build_layout_speaker_from_patch(add_speaker, format!("spk-{idx}"));
            let delay_ms = speaker.delay_ms;
            ctx.renderer.with_editable_layout(|layout| {
                layout.speakers.push(speaker);
            });
            if delay_ms > 0.0 {
                ctx.renderer
                    .live
                    .write()
                    .speakers
                    .entry(idx)
                    .or_default()
                    .delay_ms = delay_ms;
                ctx.renderer.mark_speaker_params_dirty();
            }
            sync_output_filters(ctx);
            changed = true;
        }

        if let Some(remove_idx) = patch.remove_speaker {
            let removed = ctx.renderer.with_editable_layout(|layout| {
                if remove_idx >= layout.speakers.len() {
                    false
                } else {
                    layout.speakers.remove(remove_idx);
                    true
                }
            });
            if removed {
                {
                    let mut live = ctx.renderer.live.write();
                    remap_live_speakers_remove(&mut live.speakers, remove_idx);
                }
                ctx.renderer.mark_speaker_params_dirty();
                sync_output_filters(ctx);
                changed = true;
            }
        }

        if let Some(move_speaker) = patch.move_speaker {
            let moved = ctx.renderer.with_editable_layout(|layout| {
                let len = layout.speakers.len();
                if move_speaker.from >= len
                    || move_speaker.to >= len
                    || move_speaker.from == move_speaker.to
                {
                    false
                } else {
                    let speaker = layout.speakers.remove(move_speaker.from);
                    layout.speakers.insert(move_speaker.to, speaker);
                    true
                }
            });
            if moved {
                {
                    let mut live = ctx.renderer.live.write();
                    remap_live_speakers_move(
                        &mut live.speakers,
                        move_speaker.from,
                        move_speaker.to,
                    );
                }
                ctx.renderer.mark_speaker_params_dirty();
                sync_output_filters(ctx);
                changed = true;
            }
        }

        if let Some(speaker_edits) = patch.speaker_edits {
            changed |= ctx.renderer.with_editable_layout(|layout| {
                let mut any = false;
                for speaker_patch in &speaker_edits {
                    if let Some(speaker) = layout.speakers.get_mut(speaker_patch.id) {
                        any |= apply_layout_speaker_patch(speaker, speaker_patch);
                    }
                }
                any
            });
        }

        // Stage-only: do NOT broadcast the full state bundle here. The change is
        // pending until /omniphony/control/config/layout/apply commits it; the
        // apply path is responsible for the broadcast. This avoids a 3x
        // amplification (stage → broadcast, apply → broadcast, recompute →
        // broadcast) for a single user edit, which previously fed back into the
        // studio's heatmap pull and saturated the renderer.

        // The user's own edit of the speakers in use (another layout put in
        // their place, one added, removed, moved, changed): where that
        // layout stood in for a configured one that did not load, it is
        // theirs from here on, and saved like any layout.
        if changed {
            ctx.renderer.adopt_layout_in_use();
        }
    }
    Some(effects)
}

/// The live correction filters follow the editable layout's
/// `correction_filter` entries: after an edit that moved, added or removed
/// speakers, or named a filter. Left alone when they already match, so the
/// stage reloads nothing.
fn sync_output_filters(ctx: &RuntimeControlContext) {
    refresh_output_filters(&ctx.renderer);
}

/// Rebuild the live correction filters from the editable layout and the
/// unsaved inline filters laid over it (`LiveParams::inline_filters`, by
/// speaker name), so an inline filter follows its speaker through a move, an
/// addition, a removal or a whole-layout replacement the way a file does. A
/// speaker renamed away from its inline filter loses it (the name is the
/// filter's identity, as it is the measurement protocol's output ID). Left
/// alone when the sources already match, so the stage reloads nothing.
pub fn refresh_output_filters(control: &renderer::live_params::RendererControl) {
    let layout = control.editable_layout();
    let mut live = control.live.write();
    let next =
        renderer::output_correction::OutputFilters::for_layout(&layout, &live.inline_filters);
    if *live.output_filters.sources != *next.sources {
        live.output_filters = next;
    }
}

fn config_layout_apply(_msg: &OscMessage, _ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    Some(ControlEffects {
        mark_dirty: true,
        trigger_layout_recompute: true,
        log_message: Some("OSC: layout config apply".to_string()),
        ..Default::default()
    })
}

fn config_speakers(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let patch = parse_json_string_arg::<SpeakersConfigPatch>(msg.args.first());
    if let Some(patch) = patch {
        let mut changed = false;
        let mut adopted = false;
        if let Some(speaker_edits) = patch.speaker_edits {
            let speakers = ctx.renderer.editable_layout().speakers.len();
            for speaker_patch in speaker_edits {
                // A speaker of the layout only: an index past it would make
                // a live entry, and a render update, for nothing.
                if speaker_patch.id >= speakers {
                    continue;
                }
                if let Some(delay_ms) = speaker_patch.delay_ms.map(|value| value.max(0.0)) {
                    ctx.renderer
                        .live
                        .write()
                        .speakers
                        .entry(speaker_patch.id)
                        .or_default()
                        .delay_ms = delay_ms;
                    adopted |= ctx.renderer.with_editable_layout(|layout| {
                        match layout.speakers.get_mut(speaker_patch.id) {
                            Some(speaker) => {
                                let edited = speaker.delay_ms != delay_ms;
                                speaker.delay_ms = delay_ms;
                                edited
                            }
                            None => false,
                        }
                    });
                    ctx.renderer.mark_speaker_params_dirty();
                    changed = true;
                }
                if let Some(filter) = speaker_patch.correction_filter.clone() {
                    let filter = filter.filter(|path| !path.trim().is_empty());
                    let (edited, name) = ctx.renderer.with_editable_layout(|layout| {
                        match layout.speakers.get_mut(speaker_patch.id) {
                            Some(speaker) => {
                                let edited = speaker.correction_filter != filter;
                                speaker.correction_filter = filter;
                                (edited, Some(speaker.name.clone()))
                            }
                            None => (false, None),
                        }
                    });
                    // Choosing a file (or none) for a speaker replaces an
                    // unsaved inline filter it had.
                    let dropped_inline = name.is_some_and(|name| {
                        let mut live = ctx.renderer.live.write();
                        if !live.inline_filters.contains_key(&name) {
                            return false;
                        }
                        let mut inline = (*live.inline_filters).clone();
                        inline.remove(&name);
                        live.inline_filters = std::sync::Arc::new(inline);
                        true
                    });
                    if edited || dropped_inline {
                        sync_output_filters(ctx);
                        changed = true;
                        adopted = true;
                    }
                }
                // A mute is a listening gesture, not a setting: it is
                // published, never saved (docs/persistence-policy.md).
                if let Some(muted) = speaker_patch.muted {
                    ctx.renderer
                        .live
                        .write()
                        .speakers
                        .entry(speaker_patch.id)
                        .or_default()
                        .muted = muted;
                    ctx.renderer.mark_speaker_params_dirty();
                    effects.publish_only = true;
                }
            }
        }
        if changed {
            effects.mark_dirty = true;
        }
        // A delay or a filter changed on a speaker of a stand-in layout:
        // the user's own from here on (see `config_layout`).
        if adopted {
            ctx.renderer.adopt_layout_in_use();
        }
    }
    Some(effects)
}

fn speaker_test(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let addr = msg.addr.as_str();
    let mut effects = ControlEffects::default();
    // Start/stop the per-speaker test signal. A negative index stops: the
    // client owns the trigger policy (hold, fixed burst, toggle), so the
    // renderer only ever sees "play this" or "stop".
    let idx = match msg.args.first() {
        Some(OscType::Int(v)) => *v,
        _ => {
            log::warn!("OSC {addr}: expected [speaker_idx, level, isolation]");
            return Some(effects);
        }
    };
    let next = if idx < 0 {
        None
    } else {
        let level = match msg.args.get(1) {
            Some(OscType::Float(v)) => v.clamp(0.0, 1.0),
            _ => 0.1,
        };
        let isolation = parse_string_arg(msg.args.get(2))
            .and_then(|v| renderer::live_params::TestIsolation::from_str(&v))
            .unwrap_or_default();
        Some(renderer::live_params::SpeakerTest {
            speaker_idx: idx as usize,
            level,
            isolation,
        })
    };
    let mut live = ctx.renderer.live.write();
    if live.speaker_test != next {
        live.speaker_test = next;
        // Deliberately NOT mark_dirty: the test is transient and must never
        // reach the config or a live-handoff sidecar.
        effects.log_message = Some(match next {
            Some(t) => format!(
                "OSC: speaker_test -> speaker {} at {:.3} ({})",
                t.speaker_idx,
                t.level,
                t.isolation.as_str()
            ),
            None => "OSC: speaker_test -> off".to_string(),
        });
    }
    Some(effects)
}

fn object_test(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let addr = msg.addr.as_str();
    let mut effects = ControlEffects::default();
    // Start/move/stop the object test. Studio sends one of these per pointer
    // move while dragging, so the common case is a position update on an
    // already-running test: keep it allocation-free and let the renderer
    // ramp, rather than treating a move as a stop-then-start.
    let Some(on) = parse_bool_arg(msg.args.first()) else {
        log::warn!("OSC {addr}: expected [on, x, y, z, level, size, isolation]");
        return Some(effects);
    };
    let next = if !on {
        None
    } else {
        let axis = |i: usize| match msg.args.get(i) {
            Some(OscType::Float(v)) => v.clamp(-1.0, 1.0),
            _ => 0.0,
        };
        // Default y = 1.0 (front centre) rather than 0.0 if absent, matching
        // the renderer's neutral object position.
        let position = [
            axis(1),
            match msg.args.get(2) {
                Some(OscType::Float(v)) => v.clamp(-1.0, 1.0),
                _ => 1.0,
            },
            axis(3),
        ];
        let level = match msg.args.get(4) {
            Some(OscType::Float(v)) => v.clamp(0.0, 1.0),
            _ => 0.1,
        };
        let size = match msg.args.get(5) {
            Some(OscType::Float(v)) => v.clamp(0.0, 1.0),
            _ => 0.0,
        };
        let isolation = parse_string_arg(msg.args.get(6))
            .and_then(|v| renderer::live_params::TestIsolation::from_str(&v))
            .unwrap_or_default();
        // Absent = pink noise, so a client that predates the signal
        // selector keeps getting exactly what it used to.
        let signal = parse_string_arg(msg.args.get(7))
            .and_then(|v| renderer::live_params::ObjectTestSignal::from_str(&v))
            .unwrap_or_default();
        Some(renderer::live_params::ObjectTest {
            position,
            size: [size; 3],
            level,
            isolation,
            signal,
        })
    };
    let mut live = ctx.renderer.live.write();
    if live.object_test != next {
        let was_running = live.object_test.is_some();
        let was_signal = live.object_test.map(|t| t.signal);
        live.object_test = next;
        // Deliberately NOT mark_dirty: transient like `speaker_test`, and it
        // must never reach the config or a live-handoff sidecar.
        //
        // Log only the edges. A drag is a burst of position updates, and
        // logging each one would bury the session log in noise about noise.
        effects.log_message = match (was_running, next) {
            (false, Some(t)) => Some(format!(
                "OSC: object_test -> on at [{:.2}, {:.2}, {:.2}] {:.3} ({}, {})",
                t.position[0],
                t.position[1],
                t.position[2],
                t.level,
                t.isolation.as_str(),
                t.signal.as_str()
            )),
            (true, None) => Some("OSC: object_test -> off".to_string()),
            (true, Some(t)) => was_signal
                .filter(|prev| *prev != t.signal)
                .map(|_| format!("OSC: object_test signal -> {}", t.signal.as_str())),
            _ => None,
        };
    }
    Some(effects)
}

fn object_test_rotation(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let addr = msg.addr.as_str();
    let mut effects = ControlEffects::default();
    let Some(axis_name) = parse_string_arg(msg.args.first()) else {
        log::warn!("OSC {addr}: expected [axis, radius, period, azimuth, elevation]");
        return Some(effects);
    };
    let float_at = |i: usize, fallback: f32| match msg.args.get(i) {
        Some(OscType::Float(v)) => *v,
        _ => fallback,
    };
    let axis = match renderer::live_params::RotationAxis::from_str(&axis_name) {
        Some(renderer::live_params::RotationAxis::Free { .. }) => {
            renderer::live_params::RotationAxis::Free {
                azimuth_deg: float_at(3, 0.0),
                elevation_deg: float_at(4, 0.0),
            }
        }
        Some(other) => other,
        None => {
            log::warn!("OSC {addr}: unknown axis {axis_name:?}");
            return Some(effects);
        }
    };
    let next = renderer::live_params::ObjectTestRotation {
        axis,
        // 4 covers every distance worth reaching: √3 gets to a room corner
        // from the centre, 2√3 gets there from the opposite one.
        radius: float_at(1, 0.0).clamp(0.0, 4.0),
        // Floored well above zero: a period approaching it is not a fast
        // orbit, it is a discontinuity.
        period_s: float_at(2, 4.0).clamp(0.05, 600.0),
    };
    let mut live = ctx.renderer.live.write();
    if live.object_test_rotation != next {
        let was_active = live.object_test_rotation.is_active();
        live.object_test_rotation = next;
        // Deliberately NOT mark_dirty: transient like the test itself.
        // Log only the edges — a diameter slider drag is a burst.
        effects.log_message = match (was_active, next.is_active()) {
            (false, true) => Some(format!(
                "OSC: object_test rotation -> {} axis, radius {:.2}, {:.2} s/turn",
                next.axis.as_str(),
                next.radius,
                next.period_s
            )),
            (true, false) => Some("OSC: object_test rotation -> off".to_string()),
            _ => None,
        };
    }
    Some(effects)
}

fn object_test_clip(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    // Choosing the file the `clip` signal plays. Everything expensive
    // happens here, on the control thread: read, downmix, resample,
    // normalise. The render path gets an array and an index.
    let path = parse_string_arg(msg.args.first()).unwrap_or_default();
    let path = path.trim().to_string();
    let state = if path.is_empty() {
        ctx.renderer.live.write().object_test_clip = None;
        effects.log_message = Some("OSC: object_test clip -> cleared".to_string());
        "{}".to_string()
    } else {
        let rate = ctx
            .renderer
            .sample_rate
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(1);
        match renderer::object_test::clip::load(&path, &ctx.renderer.stores(), rate) {
            Ok(clip) => {
                let name = std::path::Path::new(&clip.path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| clip.path.clone());
                effects.log_message = Some(format!(
                    "OSC: object_test clip -> {} ({:.1} s, {} Hz, {} ch{})",
                    name,
                    clip.duration_s(),
                    clip.source_rate,
                    clip.source_channels,
                    if clip.truncated { ", truncated" } else { "" }
                ));
                let json = format!(
                    "{{\"name\":{},\"path\":{},\"seconds\":{:.3},\"sourceRate\":{},\"channels\":{},\"truncated\":{}}}",
                    serde_json::Value::from(name.as_str()),
                    serde_json::Value::from(clip.path.as_str()),
                    clip.duration_s(),
                    clip.source_rate,
                    clip.source_channels,
                    clip.truncated
                );
                ctx.renderer.live.write().object_test_clip = Some(std::sync::Arc::new(clip));
                json
            }
            Err(e) => {
                // Left as it was on failure: dropping a working clip because
                // the next pick was unreadable would be a second surprise on
                // top of the first.
                effects.log_message = Some(format!("OSC: object_test clip refused: {e}"));
                format!("{{\"error\":{}}}", serde_json::Value::from(e.as_str()))
            }
        }
    };
    effects.broadcasts.push(BroadcastUpdate {
        addr: osc_contract::STATE_OBJECT_TEST_CLIP.to_string(),
        value: BroadcastValue::String(state),
    });
    Some(effects)
}

fn speaker_test_idle_feed(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let addr = msg.addr.as_str();
    let mut effects = ControlEffects::default();
    // Arm/disarm the idle feed that keeps the output chain warm while the
    // client's test pane is open. Arming always bumps the generation (even
    // when already armed) so the decode loop refreshes its keepalive
    // deadline on every re-arm.
    let Some(on) = parse_bool_arg(msg.args.first()) else {
        log::warn!("OSC {addr}: expected [on]");
        return Some(effects);
    };
    // Deliberately NOT mark_dirty: transient like speaker_test. Log only
    // the arm/disarm edges, not the periodic re-arms.
    let mut live = ctx.renderer.live.write();
    if on {
        if live.speaker_test_idle_feed_gen == 0 {
            effects.log_message = Some("OSC: speaker_test idle feed -> armed".to_string());
        }
        live.speaker_test_idle_feed_gen = live.speaker_test_idle_feed_gen.wrapping_add(1).max(1);
    } else if live.speaker_test_idle_feed_gen != 0 {
        live.speaker_test_idle_feed_gen = 0;
        effects.log_message = Some("OSC: speaker_test idle feed -> off".to_string());
    }
    Some(effects)
}

fn binaural_ear_gain(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    // Headphone L/R output gain: [ear_idx (0|1), linear_gain]. Dedicated
    // params — the ears no longer ride the first two per-speaker slots
    // (those drive the virtual FL/FR in cascaded mode).
    let idx = parse_nonnegative_u32_arg(msg.args.first());
    let gain = parse_f32_arg(msg.args.get(1));
    if let (Some(idx @ 0..=1), Some(gain)) = (idx, gain) {
        if gain.is_finite() && (0.0..=4.0).contains(&gain) {
            let mut live = ctx.renderer.live.write();
            let ear = &mut live.binaural.ears[idx as usize];
            if ear.gain != gain {
                ear.gain = gain;
                effects.mark_dirty = true;
                effects.log_message = Some(format!("OSC: binaural ear_gain {idx} -> {gain}"));
            }
        }
    }
    Some(effects)
}

fn binaural_ear_mute(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    // Headphone L/R mute: [ear_idx (0|1), 0|1].
    let idx = parse_nonnegative_u32_arg(msg.args.first());
    let mute = parse_bool_arg(msg.args.get(1));
    if let (Some(idx @ 0..=1), Some(muted)) = (idx, mute) {
        let mut live = ctx.renderer.live.write();
        let ear = &mut live.binaural.ears[idx as usize];
        if ear.muted != muted {
            ear.muted = muted;
            effects.mark_dirty = true;
            effects.log_message = Some(format!("OSC: binaural ear_mute {idx} -> {muted}"));
        }
    }
    Some(effects)
}

fn head_orientation(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    // Static head pose from Euler degrees [yaw, pitch, roll]. The live
    // head-tracking input (SensorsOSC) lands in M2; this lets Studio / tests
    // drive the pose directly. No topology rebuild (binaural is topology-free).
    let yaw = parse_f32_arg(msg.args.first()).unwrap_or(0.0);
    let pitch = parse_f32_arg(msg.args.get(1)).unwrap_or(0.0);
    let roll = parse_f32_arg(msg.args.get(2)).unwrap_or(0.0);
    let mut live = ctx.renderer.live.write();
    live.binaural
        .set_manual_pose(renderer::binaural::HeadPose::from_euler_deg(
            yaw, pitch, roll,
        ));
    // A manual pose, like the tracker's, is transient: never saved.
    effects.publish_only = true;
    effects.log_message = Some(format!("OSC: head/orientation -> {yaw},{pitch},{roll}"));
    Some(effects)
}

fn head_quat(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    // Static head pose from a raw quaternion [w, x, y, z].
    let w = parse_f32_arg(msg.args.first()).unwrap_or(1.0);
    let x = parse_f32_arg(msg.args.get(1)).unwrap_or(0.0);
    let y = parse_f32_arg(msg.args.get(2)).unwrap_or(0.0);
    let z = parse_f32_arg(msg.args.get(3)).unwrap_or(0.0);
    let mut live = ctx.renderer.live.write();
    live.binaural
        .set_manual_pose(renderer::binaural::HeadPose::from_quat(w, x, y, z));
    // A manual pose, like the tracker's, is transient: never saved.
    effects.publish_only = true;
    effects.log_message = Some("OSC: head/quat".to_string());
    Some(effects)
}

fn head_calibrate(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let step = msg.args.first().and_then(|a| match a {
        rosc::OscType::String(s) => renderer::binaural::CalibrationStep::from_str(s),
        _ => None,
    });
    let Some(step) = step else {
        return Some(ControlEffects::rejected(
            "head/calibrate expects front | left | up | reset",
        ));
    };
    let mut live = ctx.renderer.live.write();
    match live.binaural.tracking.calibrate(step) {
        Ok(done) => {
            if step == renderer::binaural::CalibrationStep::Front {
                // Looking ahead is the recenter: snap and persist it.
                live.binaural.head_pose = renderer::binaural::HeadPose::identity();
                effects.persist.push(crate::persist::PersistOp::HEAD_CENTER);
            }
            if done || step == renderer::binaural::CalibrationStep::Reset {
                effects.persist.push(crate::persist::PersistOp::HEAD_AXES);
            }
            // A calibration of the sensor on the listener's head: written
            // at once, never behind the Save button
            // (docs/persistence-policy.md).
            effects.publish_only = true;
            effects.log_message = Some(format!(
                "OSC: head/calibrate {step:?}{}",
                if done { " — axes calibrated" } else { "" }
            ));
        }
        Err(reason) => {
            // Nothing changed, but the step's state is published.
            effects.publish_only = true;
            // A well-formed step the tracker's poses do not support yet:
            // not applied, never invalid arguments.
            effects.not_applied = Some(format!("head/calibrate {step:?} refused: {reason}"));
        }
    }
    Some(effects)
}

fn head_recenter(_msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    // Capture the current raw tracker orientation as "forward" and snap the
    // rendered pose to identity so the scene faces straight ahead.
    let mut live = ctx.renderer.live.write();
    let captured = live.binaural.tracking.recenter();
    if let Err(reason) = captured
        && live.binaural.tracking.in_use()
    {
        // Nothing of the tracker's to take as forward yet: not applied,
        // the command itself is well formed.
        return Some(ControlEffects::not_applied(format!(
            "head/recenter refused: {reason}"
        )));
    }
    if captured.is_err() {
        // No tracker: only the manual pose goes back to forward.
        live.binaural
            .set_manual_pose(renderer::binaural::HeadPose::identity());
        effects.publish_only = true;
        effects.log_message = Some("OSC: head/recenter".to_string());
        return Some(effects);
    }
    live.binaural.head_pose = renderer::binaural::HeadPose::identity();
    // Persist the new reference to config right away so the centering survives
    // an engine rebuild (mpv track change) and a restart.
    effects.persist.push(crate::persist::PersistOp::HEAD_CENTER);
    effects.publish_only = true;
    effects.log_message = Some("OSC: head/recenter".to_string());
    Some(effects)
}

/// Generic backend parameter set. Two forms:
///   `[string key, <scalar value>]`              -> currently selected backend
///   `[string backend_id, string key, <value>]`  -> an explicit backend
/// The explicit form lets the UI address an inner backend (e.g. the hybrid
/// barycenter tab) even though it is not the active selection. Values are
/// stored generically (no typed field per backend) and read at the next
/// topology rebuild via the schema.
fn backend_param(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let (target, key, value_arg) = if msg.args.len() >= 3 {
        (
            parse_string_arg(msg.args.first()),
            parse_string_arg(msg.args.get(1)),
            msg.args.get(2),
        )
    } else {
        (None, parse_string_arg(msg.args.first()), msg.args.get(1))
    };
    let value = value_arg.and_then(parse_param_value);
    if let (Some(key), Some(value)) = (key, value) {
        let (backend_id, active, hybrid_legs) = {
            let live = ctx.renderer.live.read();
            (
                target.unwrap_or_else(|| live.backend_id().to_string()),
                live.backend_id().to_string(),
                (
                    live.hybrid.external_backend_id.clone(),
                    live.hybrid.internal_backend_id.clone(),
                ),
            )
        };
        if !ctx.renderer.set_backend_param(&backend_id, &key, value) {
            effects.log_message = Some(format!(
                "OSC: backend param {backend_id}.{key} refused (not a value of its declared type)"
            ));
            return Some(effects);
        }
        effects.mark_dirty = true;
        // Recompute only when the edited backend participates in the
        // active topology (the selection itself, or a leg of an active
        // hybrid). Params of an inactive backend are stored and persisted;
        // they are read at the next rebuild that involves that backend.
        let participates = backend_id == active
            || (active == "hybrid" && (backend_id == hybrid_legs.0 || backend_id == hybrid_legs.1));
        effects.trigger_layout_recompute = participates;
        effects.log_message = Some(format!(
            "OSC: backend param {backend_id}.{key} updated{}",
            if participates {
                ""
            } else {
                " (inactive backend, no rebuild)"
            }
        ));
    }
    Some(effects)
}

fn render_evaluation_mode_from_file(
    _msg: &OscMessage,
    _ctx: &RuntimeControlContext,
) -> Option<ControlEffects> {
    Some(ControlEffects {
        log_message: Some(
            "OSC: render_evaluation_mode/from_file is no longer supported".to_string(),
        ),
        ..Default::default()
    })
}

fn layout_radius_m(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    if let Some(v) = parse_f32_arg(msg.args.first()).map(|f| f.max(0.01)) {
        ctx.renderer
            .with_editable_layout(|layout| layout.radius_m = v);
        effects.mark_dirty = true;
        effects.log_message = Some(format!("OSC: layout radius_m → {}", v));
    }
    Some(effects)
}

fn spread_from_distance(msg: &OscMessage, ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    if let Some(v) = parse_bool_arg(msg.args.first()) {
        ctx.renderer.set_backend_param(
            "vbap",
            "spread_from_distance",
            renderer::backend_params::ParamValue::Bool(v),
        );
        effects.mark_dirty = true;
        effects.trigger_layout_recompute = true;
    }
    Some(effects)
}

fn spread_size_to_spread_mode(
    msg: &OscMessage,
    ctx: &RuntimeControlContext,
) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    if let Some(OscType::String(s)) = msg.args.first() {
        if let Some(mode) = renderer::render_backend::SizeToSpreadMode::from_str(
            s.trim().to_ascii_lowercase().as_str(),
        ) {
            ctx.renderer.set_backend_param(
                "vbap",
                "size_to_spread_mode",
                renderer::backend_params::ParamValue::Text(mode.as_str().to_string()),
            );
            effects.mark_dirty = true;
            // Size policy is baked into the backend now, so a rebuild is
            // required (it was previously a per-request GainCache key).
            effects.trigger_layout_recompute = true;
        }
    }
    Some(effects)
}

#[cfg(test)]
mod head_capture_tests {
    use super::*;
    use renderer::binaural::{HeadPose, HeadTrackingSource};

    fn message(addr: &str, args: Vec<OscType>) -> OscMessage {
        OscMessage {
            addr: addr.to_string(),
            args,
        }
    }

    /// After a switch to another source, neither a recenter nor a calibration
    /// step takes (or writes to the file) a pose of the source before.
    #[test]
    fn a_capture_waits_for_a_sample_of_the_source_in_use() {
        let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
        let select = |source| ctx.renderer.live.write().binaural.tracking.source = source;
        let feed = || {
            ctx.renderer.live.write().binaural.tracking.ingest(
                HeadPose::from_euler_deg(90.0, 0.0, 0.0),
                HeadPose::identity(),
                std::time::Instant::now(),
            );
        };
        let reference = || ctx.renderer.live.read().binaural.tracking.reference;
        let recenter = || {
            let msg = message(osc_contract::CONTROL_HEAD_RECENTER, vec![]);
            head_recenter(&msg, &ctx).unwrap()
        };
        let front = || {
            let front = vec![OscType::String("front".into())];
            let msg = message(osc_contract::CONTROL_HEAD_CALIBRATE, front);
            head_calibrate(&msg, &ctx).unwrap()
        };
        select(HeadTrackingSource::Sony);
        feed();
        select(HeadTrackingSource::Nx);
        let before = reference();
        for effects in [recenter(), front()] {
            assert!(effects.persist.is_empty());
            assert_eq!(effects.rejected, None);
            assert!(effects.not_applied.unwrap().contains("refused"));
            assert_eq!(reference(), before);
        }
        feed();
        let captured = recenter();
        assert_eq!(
            (
                captured.persist.len(),
                captured.rejected,
                captured.not_applied
            ),
            (1, None, None)
        );
        assert_ne!(reference(), before);
        assert_eq!(front().persist.len(), 1);

        // No tracking in use: the manual pose goes back to forward, and the
        // reference is left alone.
        {
            let mut live = ctx.renderer.live.write();
            live.binaural.tracking.source = HeadTrackingSource::Osc;
            live.binaural.tracking.address = None;
            live.binaural.head_pose = HeadPose::from_euler_deg(30.0, 0.0, 0.0);
        }
        let before = reference();
        assert!(recenter().persist.is_empty());
        assert_eq!(reference(), before);
        let live = ctx.renderer.live.read();
        assert_eq!(live.binaural.head_pose, HeadPose::identity());
    }

    // ── Every capture refusal is `not_applied`, never `invalid_arguments` ──
    //
    // A well-formed recenter or calibration step that the tracker's poses do
    // not support is not applied; only a malformed command is invalid.

    fn tracked(source: HeadTrackingSource) -> RuntimeControlContext {
        let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
        {
            let mut live = ctx.renderer.live.write();
            live.binaural.tracking.source = source;
            if source == HeadTrackingSource::Osc {
                live.binaural.tracking.address = Some("/head".into());
            }
        }
        ctx
    }

    fn feed(ctx: &RuntimeControlContext, yaw: f32, pitch: f32) {
        ctx.renderer.live.write().binaural.tracking.ingest(
            HeadPose::from_euler_deg(yaw, pitch, 0.0),
            HeadPose::identity(),
            std::time::Instant::now(),
        );
    }

    fn calibrate(ctx: &RuntimeControlContext, args: Vec<OscType>) -> ControlEffects {
        let msg = message(osc_contract::CONTROL_HEAD_CALIBRATE, args);
        head_calibrate(&msg, ctx).unwrap()
    }

    fn step(ctx: &RuntimeControlContext, step: &str) -> ControlEffects {
        calibrate(ctx, vec![OscType::String(step.into())])
    }

    fn recenter(ctx: &RuntimeControlContext) -> ControlEffects {
        let msg = message(osc_contract::CONTROL_HEAD_RECENTER, vec![]);
        head_recenter(&msg, ctx).unwrap()
    }

    #[track_caller]
    fn assert_not_applied(effects: ControlEffects, reason: &str) {
        assert_eq!(effects.rejected, None, "not invalid arguments");
        let got = effects.not_applied.expect("not applied");
        assert!(got.contains(reason), "{got:?} lacks {reason:?}");
        assert!(effects.persist.is_empty(), "nothing written");
    }

    #[test]
    fn a_recenter_with_no_sample_is_not_applied_for_every_tracked_source() {
        for source in [
            HeadTrackingSource::Osc,
            HeadTrackingSource::Nx,
            HeadTrackingSource::Sony,
        ] {
            assert_not_applied(recenter(&tracked(source)), "not sent a pose yet");
        }
    }

    #[test]
    fn a_calibration_step_with_no_sample_is_not_applied() {
        for name in ["front", "left", "up"] {
            let ctx = tracked(HeadTrackingSource::Nx);
            assert_not_applied(step(&ctx, name), "not sent a pose yet");
        }
    }

    #[test]
    fn a_left_turn_before_looking_ahead_is_not_applied() {
        let ctx = tracked(HeadTrackingSource::Nx);
        feed(&ctx, 90.0, 0.0);
        assert_not_applied(step(&ctx, "left"), "look ahead first");
    }

    #[test]
    fn a_left_step_without_a_turn_is_not_applied() {
        let ctx = tracked(HeadTrackingSource::Sony);
        feed(&ctx, 0.0, 0.0);
        assert!(step(&ctx, "front").not_applied.is_none());
        assert_not_applied(step(&ctx, "left"), "did not turn");
    }

    #[test]
    fn an_up_step_before_the_turn_is_not_applied() {
        let ctx = tracked(HeadTrackingSource::Nx);
        feed(&ctx, 0.0, 0.0);
        assert!(step(&ctx, "front").not_applied.is_none());
        feed(&ctx, 0.0, 30.0);
        assert_not_applied(step(&ctx, "up"), "then turn left");
    }

    #[test]
    fn an_up_step_without_a_nod_is_not_applied() {
        let ctx = tracked(HeadTrackingSource::Nx);
        feed(&ctx, 0.0, 0.0);
        assert!(step(&ctx, "front").not_applied.is_none());
        feed(&ctx, 90.0, 0.0);
        assert!(step(&ctx, "left").not_applied.is_none());
        feed(&ctx, 0.0, 0.0);
        assert_not_applied(step(&ctx, "up"), "did not nod");
    }

    #[test]
    fn a_nod_along_the_turn_axis_is_not_applied() {
        let ctx = tracked(HeadTrackingSource::Osc);
        feed(&ctx, 0.0, 0.0);
        assert!(step(&ctx, "front").not_applied.is_none());
        feed(&ctx, 90.0, 0.0);
        assert!(step(&ctx, "left").not_applied.is_none());
        feed(&ctx, 45.0, 0.0);
        assert_not_applied(step(&ctx, "up"), "along the turn's axis");
    }

    /// The control case: the same steps, well taken, complete the
    /// calibration, so the refusals above are the poses' and not the setup's.
    #[test]
    fn a_full_calibration_is_applied() {
        let ctx = tracked(HeadTrackingSource::Nx);
        feed(&ctx, 0.0, 0.0);
        assert!(step(&ctx, "front").not_applied.is_none());
        feed(&ctx, 90.0, 0.0);
        assert!(step(&ctx, "left").not_applied.is_none());
        feed(&ctx, 0.0, 30.0);
        let done = step(&ctx, "up");
        assert_eq!((done.rejected, done.not_applied), (None, None));
        assert!(!done.persist.is_empty());
    }

    #[test]
    fn a_malformed_calibration_is_invalid_arguments() {
        let ctx = tracked(HeadTrackingSource::Nx);
        feed(&ctx, 0.0, 0.0);
        for args in [
            vec![],
            vec![OscType::String("junk".into())],
            vec![OscType::Int(1)],
        ] {
            let effects = calibrate(&ctx, args);
            assert_eq!(effects.not_applied, None);
            assert!(effects.rejected.unwrap().contains("expects"));
        }
    }
}
