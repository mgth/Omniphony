//! Positions and lengths in metres, through the room's warp.
//!
//! A metre in the room is not a normalised unit times `scale_m`: the room
//! scales each half-axis by its own ratio (front, rear, height, lower) and
//! bends the depth axis (`map_depth`), so the same normalised step is a
//! different length on each axis, and on each side of the listener. Every
//! readout or field in metres goes through [`adm_to_meters`] /
//! [`meters_to_adm`], or through a function here built on them, never through
//! `adm * scale_m` (#906).
//!
//! The functions take the room alone and read its own `scale_m`, so a panel
//! that converts through them has no scale of its own to multiply by.

use super::channels::{adm_to_meters, meters_to_adm};
use crate::model::app_state::RoomRatio;
use crate::model::layouts::Speaker;

/// `SPEED_OF_SOUND_M_S` of the web's delay tools.
pub const SPEED_OF_SOUND_M_S: f64 = 343.0;

/// The nearest a speaker is put to the listener, in normalised units: the
/// renderer's `MIN_DISTANCE`.
const MIN_RADIUS: f64 = omniphony_geometry::f64::MIN_DISTANCE;

fn scale_of(room: &RoomRatio) -> f64 {
    room.scale_m.max(0.001)
}

fn clamp_cube(adm: [f64; 3]) -> [f64; 3] {
    adm.map(|v| v.clamp(-1.0, 1.0))
}

fn length(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn position(speaker: &Speaker) -> [f64; 3] {
    [speaker.x, speaker.y, speaker.z]
}

/// How far from the listener, in metres, a point at `adm` stands: the
/// length of its room position, which is where the scene draws it.
fn distance_m(room: &RoomRatio, adm: [f64; 3]) -> f64 {
    length(adm_to_meters(room, clamp_cube(adm), scale_of(room)))
}

/// The normalised radius along `direction` at which a point stands
/// `target_m` from the listener: the inverse of [`distance_m`] on that line.
/// The radius is held between the renderer's minimum and the wall of the
/// normalised cube, past which the position no longer moves.
///
/// The warp bends the depth axis, so there is no closed form; the distance
/// grows monotonically along the line and is bisected. It runs on an edit,
/// never per frame.
fn radius_at_distance_m(room: &RoomRatio, direction: [f64; 3], target_m: f64) -> f64 {
    let norm = length(direction);
    if !norm.is_finite() || norm <= 1e-9 || !target_m.is_finite() {
        return MIN_RADIUS;
    }
    let unit = direction.map(|v| v / norm);
    let reach = unit.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
    let wall = 1.0 / reach;
    let at = |r: f64| distance_m(room, unit.map(|v| v * r));
    if target_m >= at(wall) {
        return wall;
    }
    if target_m <= at(MIN_RADIUS) {
        return MIN_RADIUS;
    }
    let (mut lo, mut hi) = (MIN_RADIUS, wall);
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        if at(mid) < target_m {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

/// The normalised position along `adm`'s own line at which a point stands
/// `target_m` from the listener. A point at the origin has no line, and is
/// moved along +X as the web's tool did.
fn position_at_distance_m(room: &RoomRatio, adm: [f64; 3], target_m: f64) -> [f64; 3] {
    let norm = length(adm);
    let unit = if norm > 1e-6 {
        adm.map(|v| v / norm)
    } else {
        [1.0, 0.0, 0.0]
    };
    let radius = radius_at_distance_m(room, unit, target_m);
    unit.map(|v| v * radius)
}

/// The speaker editor's cartesian metre row: the speaker's room position.
pub fn speaker_metres(room: &RoomRatio, speaker: &Speaker) -> [f64; 3] {
    adm_to_meters(room, position(speaker), scale_of(room))
}

/// The normalised value of one axis of `speaker` once that axis reads
/// `metres` in the cartesian metre row. The room warp is separable, each
/// axis's metres depending on that axis alone, so only the edited axis is
/// converted back and the two others cannot drift through a round trip.
pub fn speaker_axis_from_metres(
    room: &RoomRatio,
    speaker: &Speaker,
    axis: usize,
    metres: f64,
) -> f64 {
    let scale_m = scale_of(room);
    let mut target = adm_to_meters(room, position(speaker), scale_m);
    target[axis] = metres;
    meters_to_adm(room, target, scale_m)[axis]
}

/// How far from the listener, in metres, the speaker stands: the polar
/// metre field, and the distance the delay tools align.
pub fn speaker_distance_m(room: &RoomRatio, speaker: &Speaker) -> f64 {
    distance_m(room, position(speaker))
}

/// The normalised polar distance at which the speaker, at its own azimuth
/// and elevation, stands `metres` from the listener: what the polar metre
/// field sends back as `distance`.
pub fn speaker_radius_for_metres(room: &RoomRatio, speaker: &Speaker, metres: f64) -> f64 {
    let (x, y, z) =
        omniphony_geometry::f64::from_spherical(speaker.azimuth_deg, speaker.elevation_deg, 1.0);
    radius_at_distance_m(room, [x, y, z], metres)
}

/// `computeAndApplySpeakerDelays`: the delay, in ms rounded to the µs, that
/// aligns each speaker with the farthest one, by its distance in the room.
pub fn aligned_speaker_delays_ms(room: &RoomRatio, speakers: &[Speaker]) -> Vec<f64> {
    let distances: Vec<f64> = speakers
        .iter()
        .map(|s| speaker_distance_m(room, s))
        .collect();
    aligned_delays_ms(&distances)
}

/// `adjustSpeakerDistancesFromDelays`: where each speaker should stand,
/// along its own line, for its delay to be the path it is short of the
/// farthest speaker. Never nearer than the renderer's minimum, never past
/// the wall of the normalised cube.
pub fn speaker_positions_for_delays(room: &RoomRatio, speakers: &[Speaker]) -> Vec<[f64; 3]> {
    let reference = speakers
        .iter()
        .map(|s| speaker_distance_m(room, s))
        .fold(0.0, f64::max);
    speakers
        .iter()
        .map(|s| {
            let shortfall = s.delay_ms.max(0.0) / 1000.0 * SPEED_OF_SOUND_M_S;
            position_at_distance_m(room, position(s), reference - shortfall)
        })
        .collect()
}

fn aligned_delays_ms(distances_m: &[f64]) -> Vec<f64> {
    let farthest = distances_m.iter().copied().fold(0.0, f64::max);
    distances_m
        .iter()
        .map(|d| {
            let ms = ((farthest - d) / SPEED_OF_SOUND_M_S * 1000.0).max(0.0);
            (ms * 1000.0).round() / 1000.0
        })
        .collect()
}

/// The length, in metres, the normalised cube spans along each half-axis:
/// `[x (both sides), y (rear to front), z up, z down]`. The depth warp is
/// not linear, so a cell's length on Y varies; the span divided by a cell
/// count is the mean.
pub fn cube_spans_m(room: &RoomRatio) -> [f64; 4] {
    let scale_m = scale_of(room);
    let high = adm_to_meters(room, [1.0, 1.0, 1.0], scale_m);
    let low = adm_to_meters(room, [-1.0, -1.0, -1.0], scale_m);
    [high[0] - low[0], high[1] - low[1], high[2], -low[2]]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The room of #906: 3.96 m wide, 2.30 m to the front wall, 1.28 m to
    /// the rear, 2.00 m up, 1.07 m down; the scale is the half-width.
    fn room_906() -> RoomRatio {
        let scale_m = 1.98;
        RoomRatio {
            width: 1.0,
            length: 2.30 / scale_m,
            height: 2.00 / scale_m,
            rear: 1.28 / scale_m,
            lower: 1.07 / scale_m,
            center_blend: 0.5,
            scale_m,
            sphere: false,
            direct: false,
        }
    }

    /// A speaker at `adm`, its polar form derived as the renderer derives it.
    fn speaker(adm: [f64; 3]) -> Speaker {
        let (az, el, dist) =
            omniphony_geometry::f64::hydrate_from_cartesian(adm[0], adm[1], adm[2]);
        serde_json::from_value(serde_json::json!({
            "id": "S",
            "x": adm[0],
            "y": adm[1],
            "z": adm[2],
            "azimuthDeg": az,
            "elevationDeg": el,
            "distanceM": dist,
        }))
        .unwrap()
    }

    fn close(got: f64, want: f64, tol: f64) {
        assert!((got - want).abs() < tol, "got {got}, expected {want}");
    }

    const FL_906: [f64; 3] = [-0.606_060_6, 1.0, 0.0];

    #[test]
    fn the_906_front_left_speaker_reads_its_room_distances() {
        let r = room_906();
        let fl = speaker(FL_906);
        let m = speaker_metres(&r, &fl);
        close(m[0], -1.20, 1e-6);
        // `adm * scale_m` gave 1.98 m: the front wall is 2.30 m away.
        close(m[1], 2.30, 1e-9);
        close(m[2], 0.0, 1e-12);
        // A speaker on the floor of the lower half, at the rear wall.
        let low_rear = speaker_metres(&r, &speaker([0.0, -1.0, -1.0]));
        close(low_rear[1], -1.28, 1e-9);
        close(low_rear[2], -1.07, 1e-9);
        close(
            speaker_distance_m(&r, &fl),
            (1.2_f64 * 1.2 + 2.3 * 2.3).sqrt(),
            1e-6,
        );
    }

    #[test]
    fn a_metre_typed_into_one_axis_comes_back_on_that_axis_alone() {
        let r = room_906();
        let s = speaker([-0.4, 0.3, -0.2]);
        for (axis, metres) in [(0, -0.9), (1, 1.70), (1, -1.0), (2, 1.5), (2, -0.6)] {
            let value = speaker_axis_from_metres(&r, &s, axis, metres);
            let mut moved = position(&s);
            moved[axis] = value;
            close(speaker_metres(&r, &speaker(moved))[axis], metres, 1e-6);
        }
        // 1.70 m to the front is not 1.70 / 1.98 normalised in this room.
        let y = speaker_axis_from_metres(&r, &s, 1, 1.70);
        assert!((y - 1.70 / r.scale_m).abs() > 0.05, "y = {y}");
        // A position read and written back unchanged does not move.
        let at = position(&s);
        for (axis, m) in speaker_metres(&r, &s).into_iter().enumerate() {
            close(speaker_axis_from_metres(&r, &s, axis, m), at[axis], 1e-6);
        }
    }

    #[test]
    fn a_polar_distance_in_metres_is_the_room_distance_at_those_angles() {
        let r = room_906();
        for (adm, target) in [
            ([0.0, 1.0, 0.0], 1.5),
            ([-0.5, 0.5, 0.3], 1.8),
            ([0.3, -0.8, -0.4], 1.0),
            ([0.0, 0.0, 1.0], 1.2),
        ] {
            let s = speaker(adm);
            let radius = speaker_radius_for_metres(&r, &s, target);
            // Where the renderer puts a polar speaker at that radius.
            let (x, y, z) = omniphony_geometry::f64::hydrate_from_spherical(
                s.azimuth_deg,
                s.elevation_deg,
                radius,
            );
            close(speaker_distance_m(&r, &speaker([x, y, z])), target, 1e-6);
        }
        // Straight ahead, 1.5 m is not 1.5 / 1.98 normalised.
        let ahead = speaker([0.0, 1.0, 0.0]);
        let radius = speaker_radius_for_metres(&r, &ahead, 1.5);
        assert!((radius - 1.5 / r.scale_m).abs() > 0.05, "{radius}");
        // Past the wall the speaker stops at it; never nearer than the minimum.
        close(speaker_radius_for_metres(&r, &ahead, 9.0), 1.0, 1e-12);
        close(
            speaker_radius_for_metres(&r, &ahead, 0.0),
            MIN_RADIUS,
            1e-12,
        );
    }

    #[test]
    fn nearer_speakers_wait_for_the_farthest() {
        // 3.43 m of path is 10 ms of sound.
        assert_eq!(aligned_delays_ms(&[3.43, 0.0, 1.715]), vec![0.0, 10.0, 5.0]);
        // Aligned by where the speakers stand in the room: the front-left
        // speaker of #906 is 2.594 m away, a speaker straight ahead at the
        // front wall 2.30 m, so 0.294 m of path, 0.857 ms. Read as the
        // normalised radius times the scale, it was 0.335 m, 0.977 ms.
        let delays =
            aligned_speaker_delays_ms(&room_906(), &[speaker(FL_906), speaker([0.0, 1.0, 0.0])]);
        assert_eq!(delays[0], 0.0);
        close(
            delays[1],
            ((1.2_f64 * 1.2 + 2.3 * 2.3).sqrt() - 2.3) / SPEED_OF_SOUND_M_S * 1000.0,
            1e-3,
        );
    }

    #[test]
    fn delays_move_speakers_back_to_the_distance_they_stand_for() {
        let r = room_906();
        // The second speaker is moved back, towards the front wall it can
        // still reach along its own line.
        let mut speakers = vec![speaker(FL_906), speaker([0.2, 0.9, 0.1])];
        speakers[1].delay_ms = 1.0;
        let positions = speaker_positions_for_delays(&r, &speakers);
        // The farthest speaker stays where it is.
        for (got, want) in positions[0].iter().zip(FL_906) {
            close(*got, want, 1e-9);
        }
        // Round trip through the room: the delays computed from where the
        // speakers land are the delays that were asked for.
        let landed: Vec<Speaker> = positions.iter().map(|p| speaker(*p)).collect();
        assert_eq!(aligned_speaker_delays_ms(&r, &landed), vec![0.0, 1.0]);
        // Along the speaker's own line.
        let (a, b) = (position(&speakers[1]), positions[1]);
        let cross = [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ];
        assert!(length(cross) < 1e-9, "{a:?} moved off its line to {b:?}");
        // A delay longer than the room puts the speaker at the minimum
        // radius, not behind the listener.
        speakers[1].delay_ms = 1000.0;
        let near = speaker_positions_for_delays(&r, &speakers)[1];
        close(length(near), MIN_RADIUS, 1e-12);
        assert!(near[1] > 0.0, "{near:?}");
        // A speaker with no delay is moved out to the farthest one's
        // 2.594 m; straight ahead the front wall is 2.30 m away, and it
        // stops there.
        let ahead = vec![speaker(FL_906), speaker([0.0, 0.2, 0.0])];
        let moved = speaker_positions_for_delays(&r, &ahead)[1];
        close(moved[1], 1.0, 1e-12);
    }

    #[test]
    fn the_cube_spans_the_room_on_each_half_axis() {
        let [x, y, up, down] = cube_spans_m(&room_906());
        close(x, 3.96, 1e-9);
        close(y, 2.30 + 1.28, 1e-9);
        close(up, 2.00, 1e-9);
        close(down, 1.07, 1e-9);
    }
}
