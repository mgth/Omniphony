use anyhow::{Result, anyhow};
use pipewire as pw;
use pw::spa;
use pw::spa::pod::{object, property};

use crate::control::CARRIER_MAX_CHANNELS;

pub(crate) const IEC958_CODECS_PROP: &str = "[ \"TRUEHD\", \"EAC3\", \"AC3\", \"DTS\", \"DTSHD\" ]";
/// Carriers the sink accepts, beyond the two that share the configured rate.
///
/// IEC 61937 gives each codec its own carrier: AC-3 and the DTS core sit on
/// 48 kHz, DTS-HD joins E-AC-3 and TrueHD on the 4x one. That is a property of
/// the framing, not a setting — a node that pins a single rate can only serve
/// the codecs sharing it, and refuses every other one with "no target node
/// available".
pub const IEC958_AC3_RATE_HZ: u32 = 48_000;
pub const IEC958_AC3_CHANNELS: u16 = 2;
pub const IEC958_DTS_RATE_HZ: u32 = 48_000;
pub const IEC958_DTS_CHANNELS: u16 = 2;
/// DTS-HD rides the high-bitrate carrier, eight channels wide like TrueHD's —
/// not the two-channel one its 48 kHz core uses. Stated at two channels, the
/// client sends HBR framing into a stereo format and the deframer finds no
/// burst at all.
pub const IEC958_DTSHD_RATE_HZ: u32 = 192_000;
pub const IEC958_DTSHD_CHANNELS: u16 = 8;
/// PipeWire position names, the same order as [`raw_audio_positions`]. The
/// centre is `FC`: PipeWire has no `C` position, and a name it cannot parse
/// leaves that channel unpositioned.
const IEC958_AUDIO_POSITION_PROP_8CH: &str = "[ FL FR FC LFE SL SR RL RR ]";
const IEC958_AUDIO_POSITION_PROP_2CH: &str = "[ FL FR ]";
/// PipeWire's default `clock.quantum-limit`: the largest number of frames a
/// graph cycle can carry.
const PW_QUANTUM_LIMIT_FRAMES: u32 = 8192;

fn iec958_audio_position(channels: u16) -> &'static str {
    match channels {
        2 => IEC958_AUDIO_POSITION_PROP_2CH,
        _ => IEC958_AUDIO_POSITION_PROP_8CH,
    }
}

fn iec958_codec_for_channels(channels: u16) -> u32 {
    match channels {
        2 => spa::sys::SPA_AUDIO_IEC958_CODEC_EAC3,
        _ => spa::sys::SPA_AUDIO_IEC958_CODEC_TRUEHD,
    }
}

#[derive(Copy, Clone)]
struct RawSpaPodKey(u32);

impl RawSpaPodKey {
    fn as_raw(&self) -> u32 {
        self.0
    }
}

pub fn build_pipewire_bridge_stream_properties(
    node_name: &str,
    node_description: &str,
    channels: u16,
    sample_rate_hz: u32,
    requested_latency: &str,
) -> pw::properties::PropertiesBox {
    let mut props = pw::properties::PropertiesBox::new();
    let requested_rate = format!("1/{}", sample_rate_hz);
    props.insert(*pw::keys::MEDIA_TYPE, "Audio");
    props.insert(*pw::keys::MEDIA_CATEGORY, "Playback");
    props.insert(*pw::keys::MEDIA_ROLE, "Movie");
    props.insert("media.class", "Audio/Sink");
    props.insert("node.virtual", "true");
    props.insert("node.name", node_name.to_owned());
    props.insert("node.description", node_description.to_owned());
    props.insert("media.name", node_description.to_owned());
    props.insert("audio.channels", channels.to_string());
    props.insert("audio.position", iec958_audio_position(channels));
    props.insert("iec958.codecs", IEC958_CODECS_PROP);
    props.insert("resample.disable", "true");
    props.insert("node.latency", requested_latency);
    // Preferred rate, not a pinned one. `node.force-rate` + `node.lock-rate`
    // used to hold the graph at the 4x carrier, which suited TrueHD and E-AC-3
    // but made every 48 kHz carrier unreachable: a client asking for AC-3 got
    // "no target node available", because no node accepted that rate. The rate
    // now follows the negotiated format, which `param_changed` already re-reads
    // per format.
    props.insert("node.rate", requested_rate);
    props
}

/// One Buffers param for every format a driver-following sink offers, sized
/// for the largest graph cycle of the widest one.
///
/// A sink that follows a driver (the sync host's `own` mode) gets one cycle's
/// worth per process call, so a buffer must hold a whole quantum. And it must
/// be *one* param with ranges: a fixed-stride param per format lets PipeWire
/// pair a format with another format's stride and size, and the player is
/// then asked for half a quantum per cycle (measured: mpv queued 2048 of a
/// 4096-frame cycle, i.e. half real time). Ranges as in spike S1, widened
/// to the sink's linear PCM: `max_frame_bytes` is one frame of it (eight
/// `f32` channels are 32 bytes, twice the widest IEC 958 carrier).
pub fn build_pipewire_bridge_quantum_buffers_pod(max_frame_bytes: u32) -> Result<Vec<u8>> {
    let range = |default: i32, min: i32, max: i32| {
        pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Int(pw::spa::utils::Choice(
            pw::spa::utils::ChoiceFlags::empty(),
            pw::spa::utils::ChoiceEnum::Range { default, min, max },
        )))
    };
    let max_frame_bytes = max_frame_bytes.max(32) as i32;
    let max_size = (PW_QUANTUM_LIMIT_FRAMES as i32) * max_frame_bytes;
    let obj = object! {
        spa::utils::SpaTypes::ObjectParamBuffers,
        spa::param::ParamType::Buffers,
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_BUFFERS_buffers), range(4, 2, 16)),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_BUFFERS_blocks), Int, 1i32),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_BUFFERS_size), range(max_size, 4096, max_size)),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_BUFFERS_stride), range(4, 1, max_frame_bytes)),
    };
    let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow!("Failed to serialize the quantum buffers pod: {e:?}"))?
    .0
    .into_inner();
    Ok(values)
}

pub fn build_pipewire_bridge_format_pod(
    sample_rate_hz: u32,
    channels: u16,
    param_type: spa::param::ParamType,
) -> Result<Vec<u8>> {
    build_format_pod(
        &[sample_rate_hz],
        channels,
        iec958_codec_for_channels(channels),
        param_type,
    )
}

/// Same as [`build_pipewire_bridge_format_pod`], but with the codec stated
/// rather than derived from the channel count.
///
/// The derivation only holds for the two codecs that share the 4x carrier; a
/// codec on its own carrier needs its own rate and channel count, which the
/// caller knows and the channel count alone cannot express.
pub fn build_pipewire_bridge_codec_format_pod(
    codec: u32,
    sample_rate_hz: u32,
    channels: u16,
    param_type: spa::param::ParamType,
) -> Result<Vec<u8>> {
    build_format_pod(&[sample_rate_hz], channels, codec, param_type)
}

/// Carrier rates of the codecs that ride theirs at the content's own rate
/// (AC-3, the DTS core): the first is the one a player with no preference
/// gets. A 44.1 kHz stream is passed through on a 44.1 kHz carrier, and a
/// sink that only states 48 kHz refuses it ("no target node available").
pub const IEC958_CONTENT_RATES_HZ: [u32; 3] = [48_000, 44_100, 32_000];

/// [`build_pipewire_bridge_codec_format_pod`] for a codec whose carrier runs
/// at the content's rate: any of `rates_hz`, the first by default.
pub fn build_pipewire_bridge_codec_format_pod_at_rates(
    codec: u32,
    rates_hz: &[u32],
    channels: u16,
    param_type: spa::param::ParamType,
) -> Result<Vec<u8>> {
    build_format_pod(rates_hz, channels, codec, param_type)
}

/// Advertise a linear-PCM alternative next to the IEC 61937 formats, at one
/// rate only: for a sink whose renderer runs at that rate and neither
/// resamples nor follows the stream's. A player at another rate converts on
/// its side.
///
/// A sink that only exposes an encoded format is skipped by every client that
/// builds its device list from `SPA_PARAM_EnumFormat`: Kodi's PipeWire sink
/// parses formats/rates/channels first and treats `iec958Codec` as an extra
/// capability, and the PulseAudio compatibility layer never publishes the node
/// at all. Hardware S/PDIF sinks advertise PCM *and* their codecs, so we match
/// that shape — otherwise the node stays invisible to anything but a client
/// that targets it by name.
///
/// Values are wrapped in `Choice` pods because that is what those clients
/// expect to parse; a fixed scalar reads back as an empty capability set.
pub fn build_pipewire_bridge_raw_format_pod_at(
    sample_rate_hz: u32,
    channels: u16,
    param_type: spa::param::ParamType,
) -> Result<Vec<u8>> {
    build_raw_format_pod(
        sample_rate_hz,
        &[sample_rate_hz],
        raw_audio_positions(channels),
        param_type,
    )
}

/// The linear PCM of a carrier sink (`docs/iamf-transport-plan.md`): 32-bit
/// float at one rate, on `channels` unpositioned channels (`AUX0`…). They
/// carry the 16-bit words of a burst stream, one per sample, and no audio:
/// a position would invite a mixer to treat them as the speakers they are
/// not.
pub fn build_pipewire_bridge_carrier_format_pod_at(
    sample_rate_hz: u32,
    channels: u16,
    param_type: spa::param::ParamType,
) -> Result<Vec<u8>> {
    build_raw_format_pod(
        sample_rate_hz,
        &[sample_rate_hz],
        carrier_positions(channels),
        param_type,
    )
}

/// The node properties of a carrier sink, over those of
/// [`build_pipewire_bridge_stream_properties`]: its channels by their
/// number, and nothing done to their samples.
pub fn build_pipewire_bridge_carrier_properties(
    props: &mut pw::properties::PropertiesBox,
    channels: u16,
) {
    let positions: Vec<String> = (0..channels.min(CARRIER_MAX_CHANNELS))
        .map(|n| format!("AUX{n}"))
        .collect();
    props.insert("audio.channels", positions.len().to_string());
    props.insert("audio.position", format!("[ {} ]", positions.join(" ")));
    props.insert("channelmix.disable", "true");
    props.insert("dither.noise", "0");
    props.insert("dither.method", "none");
    // No volume saved by an earlier session is put back on it.
    props.insert("state.restore-props", "false");
}

/// `AUX0` to `AUX<channels - 1>`.
fn carrier_positions(channels: u16) -> Vec<pw::spa::utils::Id> {
    (0..u32::from(channels.min(CARRIER_MAX_CHANNELS)))
        .map(|n| pw::spa::utils::Id(spa::sys::SPA_AUDIO_CHANNEL_START_Aux + n))
        .collect()
}

fn build_raw_format_pod(
    sample_rate_hz: u32,
    rates_hz: &[u32],
    positions: Vec<pw::spa::utils::Id>,
    param_type: spa::param::ParamType,
) -> Result<Vec<u8>> {
    let channels = positions.len();
    let obj = object! {
        spa::utils::SpaTypes::ObjectParamFormat,
        param_type,
        property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Audio),
        property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
        property!(
            spa::param::format::FormatProperties::AudioFormat,
            Choice,
            Enum,
            Id,
            spa::param::audio::AudioFormat::F32LE,
            spa::param::audio::AudioFormat::F32LE
        ),
        property!(
            spa::param::format::FormatProperties::AudioRate,
            pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Int(pw::spa::utils::Choice(
                pw::spa::utils::ChoiceFlags::empty(),
                pw::spa::utils::ChoiceEnum::Enum {
                    default: sample_rate_hz as i32,
                    alternatives: rates_hz.iter().map(|rate| *rate as i32).collect(),
                }
            )))
        ),
        property!(spa::param::format::FormatProperties::AudioChannels, Int, channels as i32),
        property!(
            spa::param::format::FormatProperties::AudioPosition,
            pw::spa::pod::Value::ValueArray(pw::spa::pod::ValueArray::Id(positions))
        ),
    };
    let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow!("Failed to serialize PipeWire bridge raw format pod: {e:?}"))?
    .0
    .into_inner();
    Ok(values)
}

/// Channel positions matching [`iec958_audio_position`], in the order the
/// renderer's fixed 7.1 input map expects them.
fn raw_audio_positions(channels: u16) -> Vec<pw::spa::utils::Id> {
    let raw: &[u32] = match channels {
        2 => &[
            spa::sys::SPA_AUDIO_CHANNEL_FL,
            spa::sys::SPA_AUDIO_CHANNEL_FR,
        ],
        _ => &[
            spa::sys::SPA_AUDIO_CHANNEL_FL,
            spa::sys::SPA_AUDIO_CHANNEL_FR,
            spa::sys::SPA_AUDIO_CHANNEL_FC,
            spa::sys::SPA_AUDIO_CHANNEL_LFE,
            spa::sys::SPA_AUDIO_CHANNEL_SL,
            spa::sys::SPA_AUDIO_CHANNEL_SR,
            spa::sys::SPA_AUDIO_CHANNEL_RL,
            spa::sys::SPA_AUDIO_CHANNEL_RR,
        ],
    };
    raw.iter().map(|id| pw::spa::utils::Id(*id)).collect()
}

fn build_format_pod(
    rates_hz: &[u32],
    channels: u16,
    codec: u32,
    param_type: spa::param::ParamType,
) -> Result<Vec<u8>> {
    let default_rate = rates_hz.first().copied().unwrap_or_default() as i32;
    // One rate is stated as it always was; several are a choice.
    let rate = match rates_hz {
        [_] | [] => pw::spa::pod::Value::Int(default_rate),
        rates => {
            pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Int(pw::spa::utils::Choice(
                pw::spa::utils::ChoiceFlags::empty(),
                pw::spa::utils::ChoiceEnum::Enum {
                    default: default_rate,
                    alternatives: rates.iter().map(|rate| *rate as i32).collect(),
                },
            )))
        }
    };
    let obj = object! {
        spa::utils::SpaTypes::ObjectParamFormat,
        param_type,
        property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Audio),
        property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Iec958),
        property!(spa::param::format::FormatProperties::AudioFormat, Id, spa::param::audio::AudioFormat::Encoded),
        property!(spa::param::format::FormatProperties::AudioRate, rate),
        property!(spa::param::format::FormatProperties::AudioChannels, Int, channels as i32),
        property!(
            spa::param::format::FormatProperties::AudioIec958Codec,
            pw::spa::pod::Value::Id(pw::spa::utils::Id(codec))
        ),
    };
    let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow!("Failed to serialize PipeWire bridge input format pod: {e:?}"))?
    .0
    .into_inner();
    Ok(values)
}

/// Input-port Latency param, direction INPUT — the convention a sink's input
/// port uses to advertise "time from a sample delivered here until it is
/// heard" (hardware ALSA sinks report their device buffering the same way,
/// as quantum/rate fields; we use nanoseconds because our chain spans
/// several sample rates). The sync host's own sink advertises its latency
/// target with it, and again whenever that setpoint moves.
pub fn build_pipewire_bridge_latency_pod(latency_ns: i64) -> Result<Vec<u8>> {
    let obj = object! {
        spa::utils::SpaTypes::ObjectParamLatency,
        spa::param::ParamType::Latency,
        property!(
            RawSpaPodKey(spa::sys::SPA_PARAM_LATENCY_direction),
            pw::spa::pod::Value::Id(pw::spa::utils::Id(spa::sys::SPA_DIRECTION_INPUT))
        ),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_LATENCY_minQuantum), Float, 0.0f32),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_LATENCY_maxQuantum), Float, 0.0f32),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_LATENCY_minRate), Int, 0i32),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_LATENCY_maxRate), Int, 0i32),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_LATENCY_minNs), Long, latency_ns),
        property!(RawSpaPodKey(spa::sys::SPA_PARAM_LATENCY_maxNs), Long, latency_ns),
    };
    let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow!("Failed to serialize PipeWire bridge latency pod: {e:?}"))?
    .0
    .into_inner();
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw::spa::pod::Pod;

    /// A codec format at one rate is the pod it always was; at several, the
    /// rate becomes a choice and nothing else changes.
    #[test]
    fn a_codec_format_states_one_rate_or_a_choice_of_them() {
        let codec = spa::sys::SPA_AUDIO_IEC958_CODEC_AC3;
        let enum_fmt = spa::param::ParamType::EnumFormat;
        let one = build_pipewire_bridge_codec_format_pod(codec, 48_000, 2, enum_fmt).unwrap();
        let same =
            build_pipewire_bridge_codec_format_pod_at_rates(codec, &[48_000], 2, enum_fmt).unwrap();
        assert_eq!(one, same);
        let several = build_pipewire_bridge_codec_format_pod_at_rates(
            codec,
            &IEC958_CONTENT_RATES_HZ,
            2,
            enum_fmt,
        )
        .unwrap();
        assert!(several.len() > one.len());
        assert!(Pod::from_bytes(&several).is_some());
        // 44100 and 32000 are in it, little-endian, after the default.
        for rate in [44_100i32, 32_000] {
            let needle = rate.to_le_bytes();
            assert!(several.windows(4).any(|w| w == needle), "{rate}");
            assert!(!one.windows(4).any(|w| w == needle), "{rate}");
        }
    }

    #[test]
    fn raw_positions_match_the_fixed_input_map() {
        assert_eq!(raw_audio_positions(8).len(), 8);
        assert_eq!(raw_audio_positions(2).len(), 2);
    }

    /// `audio.position` and the format pod's positions describe the same
    /// channels: every name must be one PipeWire parses, in the pod's order.
    #[test]
    fn audio_position_property_names_the_pod_positions() {
        let spa_name = |id: u32| match id {
            spa::sys::SPA_AUDIO_CHANNEL_FL => "FL",
            spa::sys::SPA_AUDIO_CHANNEL_FR => "FR",
            spa::sys::SPA_AUDIO_CHANNEL_FC => "FC",
            spa::sys::SPA_AUDIO_CHANNEL_LFE => "LFE",
            spa::sys::SPA_AUDIO_CHANNEL_SL => "SL",
            spa::sys::SPA_AUDIO_CHANNEL_SR => "SR",
            spa::sys::SPA_AUDIO_CHANNEL_RL => "RL",
            spa::sys::SPA_AUDIO_CHANNEL_RR => "RR",
            other => panic!("unexpected channel id {other}"),
        };
        for channels in [2u16, 8] {
            let expected: Vec<&str> = raw_audio_positions(channels)
                .iter()
                .map(|id| spa_name(id.0))
                .collect();
            let published: Vec<&str> = iec958_audio_position(channels)
                .trim_matches(|c| c == '[' || c == ']' || c == ' ')
                .split_whitespace()
                .collect();
            assert_eq!(published, expected, "{channels} channels");
        }
    }
}
