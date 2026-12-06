//! Speaker-layout and room-geometry controls: room ratios, per-speaker geometry
//! (position, delay, spatialization, crossover, name) and the add/remove/move/
//! apply operations on the layout.
//!
//! Each command forwards a value to the renderer over OSC.

use super::OscControlMsg;
use super::{SharedState, send_control, send_json_control};
use crate::model::app_state::RoomRatio;
use crate::osc_contract;

/// `applyRoomGeometryNow`: the five messages the web sends, in its order — the
/// scale, the blend, the box, then the two extra depths — with the model
/// updated to match so the scene does not wait for the echo.
pub fn control_room_geometry(state: &SharedState, ratio: RoomRatio) {
    state.inner.lock().unwrap().app.room_ratio = ratio.clone();
    // One room: the five are one group, refused whole when stale
    // (`ControlTx::grouped`).
    state.osc_tx.grouped(|| {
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
    });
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
    // The document and its apply are one edit: applied together, or not at
    // all (`ControlTx::grouped`).
    state.osc_tx.grouped(|| {
        control_layout_config(state, payload);
        super::render::mark_recompute_pending(state);
        control_layout_config_apply(state);
    });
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

/// Whether the speaker at `index` of the speakers shown
/// (`Live::selected_speakers`, the list an edit was made from) is still the
/// one named `name`, and still one that can be edited. An edit addressed by
/// a place is for the speaker that was shown there: a layout replaced
/// meanwhile puts another at the same place, or makes the list read-only.
fn shown_speaker_is(state: &SharedState, index: usize, name: &str) -> bool {
    let live = state.inner.lock().unwrap();
    // Nor one the renderer since said it does not have (the layout shown
    // is the one of before it said it had no speaker).
    !live.app.speakers_read_only()
        && !live.shown_layout_gone()
        && live
            .selected_speakers()
            .get(index)
            .is_some_and(|speaker| speaker.id == name)
}

/// Set the correction filter file of the speaker at `index` of the speakers
/// shown, or remove it with `None`, if that speaker is still the one named
/// `name` (see `shown_speaker_is`). Returns whether it was.
pub fn speaker_correction_filter_for(
    state: &SharedState,
    index: usize,
    name: &str,
    path: Option<String>,
) -> bool {
    let same = shown_speaker_is(state, index, name);
    if same {
        control_speaker_correction_filter(state, index as i32, path);
    }
    same
}

/// The same for a file chosen in a dialog opened while `row` was the
/// state of the speaker's place ([`speaker_row`]): a speaker that left
/// the place meanwhile is not given the file, even if another of the same
/// name took it.
pub fn speaker_correction_filter_chosen(
    state: &SharedState,
    index: usize,
    name: &str,
    row: u64,
    path: String,
) -> bool {
    speaker_row(state) == row && speaker_correction_filter_for(state, index, name, Some(path))
}

/// What a choice made for the speaker shown in the editor is bound to: it
/// changes each time the renderer's messages put another speaker at the
/// place the editor follows (see [`name_field`]).
pub fn speaker_row(state: &SharedState) -> u64 {
    state.inner.lock().unwrap().speaker_row_epoch
}

/// Name speaker `id`'s room correction filter file, or remove it with
/// `None`. The renderer loads it and reports how on `/state/speakers`; until
/// then the speaker reads as pending.
pub fn control_speaker_correction_filter(state: &SharedState, id: i32, path: Option<String>) {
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
        serde_json::json!({ "speakerEdits": [{ "id": id, "correctionFilter": path }] }),
    );
}

pub fn control_speaker_spatialize(state: &SharedState, id: i32, spatialize: i32) {
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_LAYOUT,
        serde_json::json!({ "speakerEdits": [{ "id": id.max(0), "spatialize": spatialize != 0 }] }),
    );
}

/// Rename the speaker at `index` of the speakers shown, if it is still the
/// one named `was`, over which the name was typed (see `shown_speaker_is`).
/// Returns whether it was. The rename is followed from here (see
/// [`name_field`]).
pub fn rename_speaker_shown(state: &SharedState, index: usize, was: &str, name: String) -> bool {
    let same = shown_speaker_is(state, index, was);
    if same {
        {
            let mut live = state.inner.lock().unwrap();
            let (opened_on, mut names) = match live.speaker_rename.take() {
                Some((at, opened_on, names)) if at == index => (opened_on, names),
                _ => (was.to_owned(), vec![was.to_owned()]),
            };
            // Bounded: with more names asked than answered, the oldest is
            // given up; a speaker still showing it is then another one to
            // the field, which starts anew.
            if names.len() >= RENAMES_FOLLOWED {
                names.remove(0);
            }
            names.push(name.clone());
            live.speaker_rename = Some((index, opened_on, names));
        }
        apply_layout_document(
            state,
            serde_json::json!({ "speakerEdits": [{ "id": index, "name": name }] }),
        );
    }
    same
}

/// The identity of the name field for the speaker shown at `index` under
/// the name `shown`, and whether it is another speaker than the one a
/// rename was following: what was being typed is then not its. The rename
/// is followed as each message of the renderer is applied, not as frames
/// are drawn, so a speaker that took the place between two frames is
/// another one even when it shows a name of the sequence.
pub fn name_field(state: &SharedState, index: usize, shown: &str) -> (String, bool) {
    let mut live = state.inner.lock().unwrap();
    if live.shown_layout_gone() {
        // What is shown is the layout of before the renderer said it had
        // no speaker: nothing is followed, typed or chosen for a speaker
        // that is not there, and the one that comes is another one.
        live.speaker_rename = None;
        live.speaker_rename_ended = false;
        live.speaker_row_epoch += 1;
        return (shown.to_owned(), true);
    }
    let ended = std::mem::take(&mut live.speaker_rename_ended);
    let (identity, another) = name_field_identity(&mut live.speaker_rename, index, shown);
    if another {
        // The place followed is another one, or another speaker's: a
        // choice in progress for the one of before is not for this one.
        live.speaker_row_epoch += 1;
    }
    // The speaker shown is followed from the moment its field is drawn,
    // not from its first rename: one that leaves the place before anything
    // was submitted takes what was being typed with it.
    if live.speaker_rename.is_none() {
        live.speaker_rename = Some((index, shown.to_owned(), vec![shown.to_owned()]));
    }
    (identity, another || ended)
}

/// How many names of a speaker are followed at once.
const RENAMES_FOLLOWED: usize = 8;

/// No rename is followed any more (the session or the profile changed).
pub fn forget_rename(state: &SharedState) {
    let mut live = state.inner.lock().unwrap();
    live.speaker_rename = None;
    live.speaker_rename_ended = false;
}

impl crate::osc::dispatch::Live {
    /// The layout shown is the renderer's, which it since said has no
    /// speaker (it is still shown: an empty one has nothing to draw). Not
    /// a layout of this machine selected instead.
    pub(crate) fn shown_layout_gone(&self) -> bool {
        self.app.live_layout_empty
            && self.app.selected_layout_key.as_deref() == Some("omniphony-live")
    }

    /// After a message of the renderer was applied: the speaker a rename
    /// follows still shows a name of its sequence, or the rename ended
    /// there, whatever a later message puts at its place.
    pub(crate) fn follow_speaker_rename(&mut self) {
        // On every message while a rename is followed: no allocation.
        let Some((index, opened_on, mut names)) = self.speaker_rename.take() else {
            return;
        };
        // A layout said empty has no speaker at any place, whatever is
        // still shown of the one before it.
        let shown = if self.shown_layout_gone() {
            None
        } else {
            self.selected_speakers().get(index).map(|s| s.id.as_str())
        };
        match shown.and_then(|shown| names.iter().position(|name| name == shown)) {
            Some(at) => {
                names.drain(..at);
                self.speaker_rename = Some((index, opened_on, names));
            }
            None => {
                self.speaker_rename_ended = true;
                self.speaker_row_epoch += 1;
            }
        }
    }
}

/// The identity of the name field for the speaker shown at `index` under
/// the name `shown`, and whether it is another speaker than the one a
/// rename was following. `renamed` is the rename in progress: the place,
/// the name the field was opened on, and the names the speaker may show
/// while the renderer answers. The field keeps the identity it was opened
/// under along that sequence only; a name outside it at this place is
/// another speaker's, even the very name the field was opened on (a layout
/// replaced meanwhile may hold one).
pub(crate) fn name_field_identity(
    renamed: &mut Option<crate::osc::dispatch::SpeakerRename>,
    index: usize,
    shown: &str,
) -> (String, bool) {
    match renamed {
        Some((at, opened_on, names)) if *at == index && names.iter().any(|n| n == shown) => {
            // Answered up to this name: the names of before it are no
            // longer this speaker's, and another one showing them is
            // another. The ones asked for after it are still to come.
            if let Some(at) = names.iter().position(|name| name == shown) {
                names.drain(..at);
            }
            (opened_on.clone(), false)
        }
        _ => (shown.to_owned(), renamed.take().is_some()),
    }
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

#[cfg(test)]
mod rename_tests {
    use super::name_field_identity;

    /// The name field stays the same one along a rename (the name it was
    /// opened on, the one asked, the answer) and nowhere else: a speaker
    /// showing the name the field was opened on, once the rename was
    /// answered, is another speaker, and what was being typed is not its.
    #[test]
    fn the_name_field_follows_its_rename_and_no_other_speaker() {
        let mut renamed = Some((
            0,
            "Left".to_owned(),
            vec!["Left".to_owned(), "Leftx".into()],
        ));
        // Not answered yet, then answered: the same field.
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Left"),
            ("Left".into(), false)
        );
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Leftx"),
            ("Left".into(), false)
        );
        // A layout replaced meanwhile holds its own Left at this place.
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Left"),
            ("Left".into(), true)
        );
        assert_eq!(renamed, None);
        // No rename in progress: nothing to end.
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Left"),
            ("Left".into(), false)
        );

        // Two renames asked before either answer: the first answer retires
        // the name of before it, the second the first.
        let mut renamed = Some((
            0,
            "Left".to_owned(),
            vec!["Left".to_owned(), "Leftx".into(), "Leftz".into()],
        ));
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Leftx"),
            ("Left".into(), false)
        );
        assert_eq!(
            name_field_identity(&mut renamed.clone(), 0, "Left"),
            ("Left".into(), true)
        );
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Leftz"),
            ("Left".into(), false)
        );
        assert_eq!(
            name_field_identity(&mut renamed.clone(), 0, "Leftx"),
            ("Leftx".into(), true)
        );

        // Any other name at the place, and the same name at another place.
        let chain = || {
            Some((
                0,
                "Left".to_owned(),
                vec!["Left".to_owned(), "Leftx".into()],
            ))
        };
        assert_eq!(
            name_field_identity(&mut chain(), 0, "Sub"),
            ("Sub".into(), true)
        );
        assert_eq!(
            name_field_identity(&mut chain(), 1, "Leftx"),
            ("Leftx".into(), true)
        );
    }
}
