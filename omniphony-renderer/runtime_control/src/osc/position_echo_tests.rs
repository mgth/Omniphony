use super::*;
use renderer::speaker_layout::Speaker;

fn patch(json: serde_json::Value) -> LayoutSpeakerPatch {
    serde_json::from_value(json).expect("valid LayoutSpeakerPatch")
}

fn polar(speaker: &Speaker) -> LayoutSpeakerPatch {
    patch(serde_json::json!({
        "id": 0,
        "azimuth": speaker.azimuth,
        "elevation": speaker.elevation,
        "distance": speaker.distance,
    }))
}

fn cartesian(speaker: &Speaker) -> LayoutSpeakerPatch {
    patch(serde_json::json!({ "id": 0, "x": speaker.x, "y": speaker.y, "z": speaker.z }))
}

/// mgth/Omniphony#1088, review round 1: a speaker's position sent again as
/// the speaker has it, in either coordinate system, is no edit and changes
/// nothing, whichever system the speaker was made in: the representation
/// derived from the one sent need not come back bit-identical, so the edit
/// is read from the one sent alone. A position that differs still is one.
#[test]
fn a_position_sent_again_is_no_edit() {
    let mut speakers = Vec::new();
    for azimuth in (-180..=180).step_by(5) {
        for elevation in [-30, 0, 15, 35, 60, 90] {
            for distance in [0.5_f32, 1.0, 2.236_068] {
                speakers.push(Speaker::from_polar(
                    "S",
                    azimuth as f32,
                    elevation as f32,
                    distance,
                    true,
                    0.0,
                ));
            }
        }
    }
    for x in [-1.0_f32, -0.7, -0.333_333_34, 0.0, 0.25, 0.9, 1.0] {
        for y in [-1.0_f32, -0.5, 0.1, 0.666_666_7, 1.0] {
            for z in [0.0_f32, 0.3, 1.0] {
                speakers.push(Speaker::from_cartesian("S", x, y, z, true, 0.0));
            }
        }
    }
    for original in &speakers {
        for (system, sent) in [
            ("polar", polar(original)),
            ("cartesian", cartesian(original)),
        ] {
            let mut speaker = original.clone();
            assert!(
                !apply_layout_speaker_patch(&mut speaker, &sent),
                "{system}: {:?}",
                (original.azimuth, original.elevation, original.x, original.y)
            );
            assert_eq!(
                (speaker.x, speaker.y, speaker.z),
                (original.x, original.y, original.z),
                "{system}"
            );
            assert_eq!(
                (speaker.azimuth, speaker.elevation, speaker.distance),
                (original.azimuth, original.elevation, original.distance),
                "{system}"
            );
        }
    }

    let original = Speaker::from_polar("S", -45.0, 0.0, 1.0, true, 0.0);
    let mut speaker = original.clone();
    assert!(apply_layout_speaker_patch(
        &mut speaker,
        &patch(serde_json::json!({ "id": 0, "azimuth": -35.0 }))
    ));
    assert_eq!(speaker.azimuth, -35.0);
    assert_ne!(speaker.x, original.x, "the other representation follows");
    let mut speaker = original.clone();
    assert!(apply_layout_speaker_patch(
        &mut speaker,
        &patch(serde_json::json!({ "id": 0, "x": 0.5 }))
    ));
    assert_eq!(speaker.x, 0.5);
    assert_ne!(
        speaker.azimuth, original.azimuth,
        "the other representation follows"
    );
}
