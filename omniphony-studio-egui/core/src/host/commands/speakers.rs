//! Speaker-layout and room-geometry controls: room ratios, per-speaker geometry
//! (position, delay, spatialization, crossover, name) and the add/remove/move/
//! apply operations on the layout.
//!
//! Each command forwards a value to the renderer over OSC.

use super::OscControlMsg;
use super::{SharedState, send_control, send_json_control};
use crate::model::app_state::{MeasuredFilterId, RoomRatio};
use crate::osc_contract;

/// `applyRoomGeometryNow`: the five messages the web sends, in its order — the
/// scale, the blend, the box, then the two extra depths — with the model
/// updated to match so the scene does not wait for the echo.
pub fn control_room_geometry(state: &SharedState, ratio: RoomRatio) {
    state.inner.lock().unwrap().app.room_ratio = ratio.clone();
    control_layout_radius_m(state, ratio.scale_m as f32);
    control_room_ratio_center_blend(state, ratio.center_blend as f32);
    control_room_ratio(
        state,
        ratio.width as f32,
        ratio.length as f32,
        ratio.height as f32,
    );
    control_room_ratio_rear(state, ratio.rear as f32);
    control_room_ratio_lower(state, ratio.lower as f32);
}

/// The scene follows the room form while it is being dragged, and the renderer
/// waits for the release: sent every frame, a drag would re-plan the layout at
/// the frame rate. Nothing goes on the wire here.
pub fn preview_room_geometry(state: &SharedState, ratio: RoomRatio) {
    state.inner.lock().unwrap().app.room_ratio = ratio;
}

pub fn control_room_ratio(state: &SharedState, width: f32, length: f32, height: f32) {
    let w = width.max(0.01);
    let l = length.max(0.01);
    let h = height.max(0.01);
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloats3 {
            address: osc_contract::CONTROL_ROOM_RATIO.to_string(),
            a: w,
            b: l,
            c: h,
        },
    );
}

pub fn control_room_ratio_rear(state: &SharedState, value: f32) {
    let v = value.max(0.01);
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_ROOM_RATIO_REAR.to_string(),
            value: v,
        },
    );
}

pub fn control_room_ratio_lower(state: &SharedState, value: f32) {
    let v = value.max(0.01);
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_ROOM_RATIO_LOWER.to_string(),
            value: v,
        },
    );
}

pub fn control_room_ratio_center_blend(state: &SharedState, value: f32) {
    let v = value.clamp(0.0, 1.0);
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_ROOM_RATIO_CENTER_BLEND.to_string(),
            value: v,
        },
    );
}

pub fn control_layout_radius_m(state: &SharedState, value: f32) {
    let v = value.max(0.01);
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "radiusM": v }),
    );
}

pub fn control_layout_config(state: &SharedState, payload: serde_json::Value) {
    send_json_control(&state.osc_tx, osc_contract::CONTROL_CONFIG_LAYOUT, payload);
}

pub fn control_layout_config_apply(state: &SharedState) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendNoArgs {
            address: osc_contract::CONTROL_CONFIG_LAYOUT_APPLY.to_string(),
        },
    );
}

/// Send a layout document, arm the recompute and commit it: the three steps
/// that always go together when a whole layout changes (an import applied, a
/// speaker added).
pub fn apply_layout_document(state: &SharedState, payload: serde_json::Value) {
    control_layout_config(state, payload);
    super::render::mark_recompute_pending(state);
    control_layout_config_apply(state);
}

pub fn control_speakers_config(state: &SharedState, payload: serde_json::Value) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        payload,
    );
}

pub fn control_speaker_az(state: &SharedState, id: i32, value: f32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "azimuth": value }] }),
    );
}

pub fn control_speaker_el(state: &SharedState, id: i32, value: f32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "elevation": value }] }),
    );
}

pub fn control_speaker_distance(state: &SharedState, id: i32, value: f32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "distance": value.max(0.01) }] }),
    );
}

pub fn control_speaker_x(state: &SharedState, id: i32, value: f32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "x": value.clamp(-1.0, 1.0) }] }),
    );
}

pub fn control_speaker_y(state: &SharedState, id: i32, value: f32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "y": value.clamp(-1.0, 1.0) }] }),
    );
}

pub fn control_speaker_z(state: &SharedState, id: i32, value: f32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "z": value.clamp(-1.0, 1.0) }] }),
    );
}

pub fn control_speaker_coord_mode(state: &SharedState, id: i32, value: String) {
    let normalized = if value.trim().eq_ignore_ascii_case("cartesian") {
        "cartesian"
    } else {
        "polar"
    };
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "coordMode": normalized }] }),
    );
}

pub fn control_speaker_delay(state: &SharedState, id: i32, delay_ms: f32) {
    let v = delay_ms.max(0.0);
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "delayMs": v }] }),
    );
}

/// Where the speaker at `index` of `rows` (the names then) is now, and the
/// names now: rows move and go while a file is picked for one. `None` when it
/// is gone, when which one it is is not known, or when the speakers can no
/// longer be edited.
pub(crate) fn locate_speaker(
    state: &SharedState,
    index: i32,
    rows: &[String],
) -> Option<(i32, Vec<String>)> {
    let live = state.inner.lock().unwrap();
    if live.app.speakers_read_only() {
        return None;
    }
    let now: Vec<String> = live
        .selected_speakers()
        .iter()
        .map(|speaker| speaker.id.clone())
        .collect();
    let at = usize::try_from(index).ok()?;
    let name = rows.get(at)?;
    let only = |list: &[String]| {
        let mut found = (0..list.len()).filter(|&row| list[row] == *name);
        found.next().filter(|_| found.next().is_none())
    };
    // Nothing moved, but for a new name on that very row.
    let in_place = now.len() == rows.len()
        && (0..now.len()).all(|row| row == at || now[row] == rows[row])
        && !(now[at] != *name && now.contains(name));
    let row = if in_place {
        at
    } else {
        only(rows).and(only(&now))?
    };
    Some((i32::try_from(row).ok()?, now))
}

/// Name speaker `id`'s room correction filter file, or remove it with
/// `None`. The renderer loads it and reports how on `/state/speakers`; until
/// then the speaker reads as pending. `replaces` is the unsaved measured
/// filter shown when the user chose: the renderer keeps any other.
pub fn control_speaker_correction_filter(
    state: &SharedState,
    id: i32,
    path: Option<String>,
    replaces: Option<MeasuredFilterId>,
) {
    use crate::model::app_state::SpeakerCorrection;
    let id = id.max(0);
    let path = path.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
    {
        let mut live = state.inner.lock().unwrap();
        if let Some(speaker) = live
            .app
            .layouts
            .iter_mut()
            .find(|layout| layout.key == "omniphony-live")
            .and_then(|layout| layout.speakers.get_mut(id as usize))
        {
            speaker.correction_filter = path.clone();
        }
        // The renderer may refuse this: the layout it then sends again is the
        // one it last sent, and has to be read all the same.
        live.app.last_layout_state_hash = None;
        let key = id.to_string();
        // A file (or none) replaces a measured filter that was not saved.
        live.app.speaker_live_corrections.remove(&key);
        if path.is_some() {
            live.app
                .speaker_corrections
                .insert(key, SpeakerCorrection::Pending);
        } else {
            live.app.speaker_corrections.remove(&key);
        }
    }
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        serde_json::json!({ "speakerEdits": [{
            "id": id,
            "correctionFilter": path,
            "replacesMeasured": replaces,
        }] }),
    );
}

pub fn control_speaker_spatialize(state: &SharedState, id: i32, spatialize: i32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "spatialize": spatialize != 0 }] }),
    );
}

pub fn control_speaker_name(state: &SharedState, id: i32, name: String) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "name": trimmed }] }),
    );
}

pub fn control_speaker_freq_low(state: &SharedState, id: i32, freq_low: f32) {
    let value = if freq_low > 0.0 {
        serde_json::Value::from(freq_low)
    } else {
        serde_json::Value::Null
    };
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "freqLow": value }] }),
    );
}

pub fn control_speaker_freq_high(state: &SharedState, id: i32, freq_high: f32) {
    let value = if freq_high > 0.0 {
        serde_json::Value::from(freq_high)
    } else {
        serde_json::Value::Null
    };
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "freqHigh": value }] }),
    );
}

/// Commit the layout. Every apply re-plans it, so the recompute is armed
/// here rather than by each caller.
pub fn control_speakers_apply(state: &SharedState) {
    super::render::mark_recompute_pending(state);
    send_control(
        &state.osc_tx,
        OscControlMsg::SendNoArgs {
            address: osc_contract::CONTROL_CONFIG_LAYOUT_APPLY.to_string(),
        },
    );
}

pub fn control_speakers_add(
    state: &SharedState,
    name: String,
    azimuth: f32,
    elevation: f32,
    distance: f32,
    spatialize: i32,
    delay_ms: f32,
) {
    let n = if name.trim().is_empty() {
        "speaker"
    } else {
        name.trim()
    };
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({
            "addSpeaker": {
                "name": n,
                "azimuth": azimuth,
                "elevation": elevation,
                "distance": distance.max(0.01),
                "spatialize": spatialize != 0,
                "delayMs": delay_ms.max(0.0)
            }
        }),
    );
    control_speakers_apply(state);
}

pub fn control_speakers_remove(state: &SharedState, index: i32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "removeSpeaker": index.max(0) }),
    );
    control_speakers_apply(state);
}

pub fn control_speakers_move(state: &SharedState, from: i32, to: i32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "moveSpeaker": { "from": from.max(0), "to": to.max(0) } }),
    );
    control_speakers_apply(state);
}

/// The user cleared speaker `index`'s correction filter, `shown` when it was
/// an unsaved measured one: a choice, so a filter upload still under way
/// loses to it.
pub fn clear_speaker_correction_filter(
    state: &SharedState,
    index: i32,
    shown: Option<MeasuredFilterId>,
) {
    super::engine_files::choose(state, crate::osc::Setting::CorrectionFilter(index), |_| {
        control_speaker_correction_filter(state, index, None, shown)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::apply::{apply_layout_domain_state, apply_speakers_domain_state};

    /// Removing a measured filter names the one it was removed from on the
    /// screen, which the renderer asks before it erases it, whatever came
    /// since. When it refuses, the state it sends again brings back what the
    /// edit had taken off the screen.
    #[test]
    fn removing_a_measured_filter_names_the_one_shown() {
        const LAYOUT: &str = r#"{"speakers":[{"name":"L","azimuth":-30,"elevation":0,"distance":1,
            "correctionFilter":"/f/L.wav"}]}"#;
        const FILE: &str = r#"{"speakers":[{"id":0,"correction":{"origin":"file","file":"/f/L.wav","state":"pending"}}]}"#;
        const MEASURED: &str = r#"{"speakers":[{"id":0,"correction":{"origin":"live","state":"pending",
            "hash":"0123456789abcdef","sourceRate":44100}}]}"#;
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let receive = |speakers: &str| {
            let mut live = state.inner.lock().unwrap();
            apply_layout_domain_state(&mut live.app, LAYOUT);
            assert!(apply_speakers_domain_state(&mut live.app, speakers));
            (
                live.app.layouts[0].speakers[0].correction_filter.clone(),
                live.app.speaker_live_corrections.get("0").cloned(),
            )
        };
        let sent = || format!("{:?}", rx.try_iter().last().expect("an edit"));

        // Shown the file, then a measurement comes in before the edit.
        let (_, shown) = receive(FILE);
        receive(MEASURED);
        clear_speaker_correction_filter(&state, 0, shown);
        let edit = sent();
        assert!(!edit.contains("0123456789abcdef"), "{edit}");

        // Refused: the same state again, with the filter it did not know of.
        let (file, shown) = receive(MEASURED);
        assert_eq!(file.as_deref(), Some("/f/L.wav"));
        clear_speaker_correction_filter(&state, 0, shown);
        let edit = sent().replace('\\', "");
        assert!(
            edit.contains(r#""replacesMeasured":{"hash":"0123456789abcdef","sourceRate":44100}"#),
            "{edit}"
        );
    }
}
