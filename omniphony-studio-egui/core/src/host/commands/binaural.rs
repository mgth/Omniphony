//! Binaural (headphone) output controls: output-mode toggle, HRIR source, and
//! the head-tracking settings (source, OSC address and format, Sony port,
//! smoothing, invert, recenter).
//!
//! Each command forwards a value to the renderer over OSC.

use super::OscControlMsg;
use super::{SharedState, send_control};
use crate::model::binaural::{BRIR, OutputMode, TrackingSource, hrir_source};
use crate::osc_contract;

/// The output-mode select's choice as one command: the output, the binaural
/// mode, and the source the choice implies. The direct path has no use for
/// a measured room, so choosing it over a `brir` source brings the source
/// back to the embedded KEMAR set first — the renderer would otherwise keep
/// forcing the virtual room, and the select would snap back. The source
/// goes before the mode, so the path that renders changes once. Not
/// optimistic: the renderer's echo moves the select.
pub fn select_output_mode(state: &SharedState, mode: OutputMode) {
    let leaves_room = mode == OutputMode::BinauralDirect && {
        let live = state.read();
        hrir_source(live.app.binaural.as_ref()) == Some(BRIR)
    };
    match mode {
        OutputMode::Speaker => control_output_mode(state, "speaker".into()),
        OutputMode::BinauralDirect => {
            if leaves_room {
                choose_hrir_source(state, "saf".into());
            }
            control_output_mode(state, "binaural".into());
            control_binaural_mode(state, "direct".into());
        }
        OutputMode::BinauralCascaded => {
            control_output_mode(state, "binaural".into());
            control_binaural_mode(state, "cascaded".into());
        }
    }
}

pub fn control_output_mode(state: &SharedState, value: String) {
    let normalized = value.trim().to_ascii_lowercase();
    if !matches!(normalized.as_str(), "speaker" | "binaural") {
        return;
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_OUTPUT_MODE.to_string(),
            value: normalized,
        },
    );
}

pub fn control_binaural_mode(state: &SharedState, value: String) {
    // Binaural stage input: per-object HRTF ("direct") or the fixed
    // virtual-speaker cascade ("cascaded").
    let normalized = value.trim().to_ascii_lowercase();
    if !matches!(normalized.as_str(), "direct" | "cascaded") {
        return;
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_BINAURAL_MODE.to_string(),
            value: normalized,
        },
    );
}

pub fn control_ear_gain(state: &SharedState, ear: u32, value: f32) {
    // Headphone L/R output gain: dedicated ear params (the ears no longer
    // ride the first two per-speaker slots).
    if ear > 1 || !value.is_finite() {
        return;
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_BINAURAL_EAR_GAIN.to_string(),
            args: vec![
                rosc::OscType::Int(ear as i32),
                rosc::OscType::Float(value.clamp(0.0, 4.0)),
            ],
        },
    );
}

pub fn control_ear_mute(state: &SharedState, ear: u32, muted: bool) {
    // Headphone L/R mute (solo is composed client-side from the two mutes).
    if ear > 1 {
        return;
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_BINAURAL_EAR_MUTE.to_string(),
            args: vec![
                rosc::OscType::Int(ear as i32),
                rosc::OscType::Int(if muted { 1 } else { 0 }),
            ],
        },
    );
}

pub fn control_hrir_source(state: &SharedState, value: String) {
    // "synthetic" | "saf"/"kemar" | "sofa:<path>".
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_BINAURAL_HRIR_SOURCE.to_string(),
            value: value.trim().to_string(),
        },
    );
}

pub fn control_brir_file(state: &SharedState, path: &str) {
    // A room response: the source string carries the file, like "sofa:".
    control_hrir_source(state, format!("brir:{}", path.trim()));
}

pub fn control_brir_head_tracking(state: &SharedState, keep_all: Option<bool>) {
    // Which measured head orientations of the room stay resident: `None`
    // ("auto") follows the head-tracking address, `Some` forces all / front.
    let address = osc_contract::CONTROL_BINAURAL_BRIR_HEAD_TRACKING.to_string();
    let msg = match keep_all {
        None => OscControlMsg::SendString {
            address,
            value: "auto".to_string(),
        },
        Some(all) => OscControlMsg::SendArgs {
            address,
            args: vec![rosc::OscType::Int(i32::from(all))],
        },
    };
    send_control(&state.osc_tx, msg);
}

pub fn control_brir_max_length(state: &SharedState, seconds: f32) {
    // Longest room response kept, seconds (0 = whole responses).
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_BRIR_MAX_LENGTH.to_string(),
            value: seconds.clamp(0.0, 10.0),
        },
    );
}

pub fn control_brir_room_level(state: &SharedState, db: f32) {
    // Level of the room against the direct sound, above 150 Hz (registry
    // option `brir_room_level_db`; 0 dB = as measured).
    super::engine::control_option(
        state,
        "brir_room_level_db".to_string(),
        serde_json::json!(db.clamp(-30.0, 6.0)),
    );
}

pub fn control_brir_tail_floor(state: &SharedState, db: f32) {
    // Decibels below a response's total energy at which its tail is cut.
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_BRIR_TAIL_FLOOR.to_string(),
            value: db.clamp(20.0, 120.0),
        },
    );
}

pub fn control_binaural_unit_scale(state: &SharedState, value: f32) {
    // Metres per ADM unit (isotropic distance scale).
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_UNIT_SCALE.to_string(),
            value: value.clamp(0.01, 100.0),
        },
    );
}

pub fn control_binaural_head_radius(state: &SharedState, value: f32) {
    // Effective head radius in metres (half the inter-ear distance).
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_HEAD_RADIUS.to_string(),
            value: value.clamp(0.05, 0.15),
        },
    );
}

pub fn control_binaural_reflections_enabled(state: &SharedState, enable: i32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_BINAURAL_REFLECTIONS_ENABLED.to_string(),
            value: if enable != 0 { 1 } else { 0 },
        },
    );
}

pub fn control_binaural_reflections_level(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_REFLECTIONS_LEVEL.to_string(),
            value: value.clamp(0.0, 1.0),
        },
    );
}

pub fn control_binaural_reflections_wall_cutoff(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_REFLECTIONS_WALL_CUTOFF.to_string(),
            value: value.clamp(1_000.0, 20_000.0),
        },
    );
}

pub fn control_binaural_reflections_room(state: &SharedState, axis: String, value: f32) {
    // axis: "width" | "depth" | "height"; value in metres.
    let address = match axis.as_str() {
        "width" => osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_WIDTH,
        "depth" => osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_DEPTH,
        "height" => osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_HEIGHT,
        _ => return,
    };
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: address.to_string(),
            value: value.clamp(1.0, 20.0),
        },
    );
}

pub fn control_binaural_reverb_enabled(state: &SharedState, enable: i32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_BINAURAL_REVERB_ENABLED.to_string(),
            value: if enable != 0 { 1 } else { 0 },
        },
    );
}

pub fn control_binaural_reverb_level(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_REVERB_LEVEL.to_string(),
            value: value.clamp(0.0, 1.0),
        },
    );
}

pub fn control_binaural_reverb_rt60(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_REVERB_RT60.to_string(),
            value: value.clamp(0.1, 3.0),
        },
    );
}

pub fn control_binaural_reverb_size(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_REVERB_SIZE.to_string(),
            value: value.clamp(0.5, 2.0),
        },
    );
}

pub fn control_binaural_reverb_rt60_low_ratio(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_REVERB_RT60_LOW_RATIO.to_string(),
            value: value.clamp(0.25, 4.0),
        },
    );
}

pub fn control_binaural_reverb_rt60_high_ratio(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_BINAURAL_REVERB_RT60_HIGH_RATIO.to_string(),
            value: value.clamp(0.25, 4.0),
        },
    );
}

pub fn control_binaural_diffuse_field_eq(state: &SharedState, enable: i32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_BINAURAL_DIFFUSE_FIELD_EQ.to_string(),
            value: if enable != 0 { 1 } else { 0 },
        },
    );
}

/// Read room coordinates on the listener's sphere on the direct headphone
/// path, rather than in the room cube (#773).
pub fn control_binaural_sphere_coordinates(state: &SharedState, enable: bool) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_BINAURAL_SPHERE_COORDINATES.to_string(),
            value: i32::from(enable),
        },
    );
}

pub fn control_binaural_air_absorption(state: &SharedState, enable: i32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_BINAURAL_AIR_ABSORPTION.to_string(),
            value: if enable != 0 { 1 } else { 0 },
        },
    );
}

pub fn control_head_calibrate(state: &SharedState, step: String) {
    // step: "front" | "left" | "up" | "reset".
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_HEAD_CALIBRATE.to_string(),
            value: step,
        },
    );
}

pub fn control_head_recenter(state: &SharedState) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_HEAD_RECENTER.to_string(),
            value: 1,
        },
    );
}

/// The OSC address head poses arrive on.
pub fn control_head_tracking_address(state: &SharedState, value: String) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_HEAD_TRACKING_ADDRESS.to_string(),
            value: value.trim().to_string(),
        },
    );
}

pub fn control_head_tracking_format(state: &SharedState, value: String) {
    let normalized = value.trim().to_ascii_lowercase();
    if !matches!(normalized.as_str(), "auto" | "quat" | "rotvec" | "euler") {
        return;
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_HEAD_TRACKING_FORMAT.to_string(),
            value: normalized,
        },
    );
}

pub fn control_head_tracking_smoothing(state: &SharedState, value: f32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_HEAD_TRACKING_SMOOTHING.to_string(),
            value: value.clamp(0.0, 0.999),
        },
    );
}

pub fn control_head_tracking_invert(state: &SharedState, enable: i32) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_HEAD_TRACKING_INVERT.to_string(),
            value: if enable != 0 { 1 } else { 0 },
        },
    );
}

/// Where head poses come from. The hardware sources make the engine start
/// its tracker helper; the OSC address and format stay as they are.
pub fn control_head_tracking_source(state: &SharedState, source: TrackingSource) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_HEAD_TRACKING_SOURCE.to_string(),
            value: source.as_str().to_string(),
        },
    );
}

/// The Sony Head Tracker app's UDP port, as typed. Anything but a port in
/// 1..=65535 is not sent; returns whether it was sent.
pub fn control_head_tracking_sony_port(state: &SharedState, typed: &str) -> bool {
    let Some(port) = typed.trim().parse::<u16>().ok().filter(|p| *p != 0) else {
        return false;
    };
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_HEAD_TRACKING_SONY_PORT.to_string(),
            value: i32::from(port),
        },
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::Control;
    use rosc::OscType;

    fn state_with(
        binaural: serde_json::Value,
    ) -> (SharedState, std::sync::mpsc::Receiver<Control>) {
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        state.inner.lock().unwrap().app.binaural = Some(binaural);
        (state, rx)
    }

    fn sent(rx: &std::sync::mpsc::Receiver<Control>) -> Vec<(String, String)> {
        rx.try_iter()
            .map(|control| match control {
                Control::Send { address, args } => {
                    let [OscType::String(value)] = args.as_slice() else {
                        panic!("one string expected on {address}: {args:?}");
                    };
                    (address, value.clone())
                }
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// Choosing the direct path over a measured room brings the source back
    /// to KEMAR before the mode changes; over an HRTF, the source is left
    /// alone, and so is it when the virtual room or the speakers are chosen.
    #[test]
    fn the_direct_path_leaves_a_measured_room_for_kemar() {
        let room = serde_json::json!({
            "outputMode": "binaural", "mode": "cascaded",
            "modeEffective": "cascaded", "hrirSource": "brir",
        });
        let (state, rx) = state_with(room.clone());
        select_output_mode(&state, OutputMode::BinauralDirect);
        assert_eq!(
            sent(&rx),
            vec![
                (
                    osc_contract::CONTROL_BINAURAL_HRIR_SOURCE.to_owned(),
                    "saf".to_owned()
                ),
                (
                    osc_contract::CONTROL_OUTPUT_MODE.to_owned(),
                    "binaural".to_owned()
                ),
                (
                    osc_contract::CONTROL_BINAURAL_MODE.to_owned(),
                    "direct".to_owned()
                ),
            ]
        );
        select_output_mode(&state, OutputMode::BinauralCascaded);
        assert_eq!(
            sent(&rx),
            vec![
                (
                    osc_contract::CONTROL_OUTPUT_MODE.to_owned(),
                    "binaural".to_owned()
                ),
                (
                    osc_contract::CONTROL_BINAURAL_MODE.to_owned(),
                    "cascaded".to_owned()
                ),
            ]
        );
        select_output_mode(&state, OutputMode::Speaker);
        assert_eq!(
            sent(&rx),
            vec![(
                osc_contract::CONTROL_OUTPUT_MODE.to_owned(),
                "speaker".to_owned()
            )]
        );

        let hrtf = serde_json::json!({
            "outputMode": "binaural", "mode": "cascaded",
            "modeEffective": "cascaded", "hrirSource": "sofa",
        });
        let (state, rx) = state_with(hrtf);
        select_output_mode(&state, OutputMode::BinauralDirect);
        assert_eq!(
            sent(&rx),
            vec![
                (
                    osc_contract::CONTROL_OUTPUT_MODE.to_owned(),
                    "binaural".to_owned()
                ),
                (
                    osc_contract::CONTROL_BINAURAL_MODE.to_owned(),
                    "direct".to_owned()
                ),
            ]
        );
    }

    /// The source goes as its code; the port only when it is one, as an
    /// int; the address trimmed.
    #[test]
    fn the_tracker_helper_settings_send_what_the_engine_takes() {
        let (state, rx) = state_with(serde_json::json!({}));
        control_head_tracking_source(&state, TrackingSource::Nx);
        assert_eq!(
            sent(&rx),
            vec![(
                osc_contract::CONTROL_HEAD_TRACKING_SOURCE.to_owned(),
                "nx".to_owned()
            )]
        );

        for bad in ["", "0", "65536", "-1", "port"] {
            assert!(!control_head_tracking_sony_port(&state, bad), "{bad}");
        }
        assert!(control_head_tracking_sony_port(&state, " 5000 "));
        let ports: Vec<_> = rx
            .try_iter()
            .map(|control| match control {
                Control::Send { address, args } => (address, args),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            ports,
            vec![(
                osc_contract::CONTROL_HEAD_TRACKING_SONY_PORT.to_owned(),
                vec![OscType::Int(5000)]
            )]
        );

        control_head_tracking_address(&state, " /b/rotation ".into());
        assert_eq!(
            sent(&rx),
            vec![(
                osc_contract::CONTROL_HEAD_TRACKING_ADDRESS.to_owned(),
                "/b/rotation".to_owned()
            )]
        );
    }
}

/// The user chose a built-in HRIR source (or one the engine reads by path):
/// a choice, so an HRTF upload or download still under way loses to it.
pub fn choose_hrir_source(state: &SharedState, value: String) {
    super::engine_files::choose(state, crate::osc::Setting::Hrir, |_| {
        control_hrir_source(state, value)
    });
}
