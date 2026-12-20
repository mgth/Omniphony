//! Positions and lengths in metres, as the renderer places them in the room.
//!
//! A metre in the room is not a normalised unit times `scale_m`: the room
//! scales each half-axis by its own ratio (front, rear, height, lower) and
//! bends the depth axis (`map_depth`), so the same normalised step is a
//! different length on each axis, and on each side of the listener. Every
//! readout or field in metres goes through [`adm_to_meters`] /
//! [`meters_to_adm`], or through a function here built on them, never through
//! `adm * scale_m` (#906).
//!
//! A speaker is placed by its coordinate mode, as the renderer places it
//! (`SpeakerLayout::spatializable_positions_for_room` and
//! `spatializable_radii_for_room`, the cascade's `bin_pos`): a cartesian
//! entry is a fraction of the room and is warped with it; a polar entry
//! states its direction and its distance, which the renderer pans by
//! unwarped, so its metres are its stated distance times the scale, as
//! before #906. (The renderer hydrates a polar entry's position clamped to
//! the cube, and its virtual-room stages read that point, so an entry stated
//! past the cube is heard nearer, and possibly at another angle, than it
//! states. The editor shows, edits and aligns delays on the stated distance,
//! so a value typed in reads back as typed.)
//!
//! A value that is not a finite number changes nothing: a field cannot move
//! a speaker to NaN, or to the far wall by way of it.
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

/// Whether the renderer warps the speaker with the room: a cartesian entry
/// only (the renderer's `coord_mode.eq_ignore_ascii_case("cartesian")`).
fn is_cartesian(speaker: &Speaker) -> bool {
    speaker.coord_mode.eq_ignore_ascii_case("cartesian")
}

/// Where a cartesian speaker at `adm` stands, in metres from the listener.
fn cartesian_distance_m(room: &RoomRatio, adm: [f64; 3]) -> f64 {
    length(adm_to_meters(room, clamp_cube(adm), scale_of(room)))
}

/// The normalised radius along `direction` at which a cartesian speaker
/// stands `target_m` from the listener: the inverse of
/// [`cartesian_distance_m`] on that line, held between the renderer's
/// minimum and the wall of the normalised cube, past which the position no
/// longer moves.
///
/// The depth warp is a cubic with no closed-form inverse, so the distance
/// is bisected along the line. It grows monotonically where `map_depth`
/// does, which is while the slope at the listener is at most four times
/// each half's own ratio. Beyond that, in a room far shallower on one side
/// than its blend implies, the warp rises and dips (by centimetres, and in
/// the most extreme rooms past the wall's own value): the bisection lands
/// on one of the positions at the distance, and a distance at or past the
/// wall's is held at the wall even where a nearer position reaches it, as
/// `inverse_map_depth` holds a depth. It runs on an edit, never per frame.
fn radius_at_distance_m(room: &RoomRatio, direction: [f64; 3], target_m: f64) -> f64 {
    let norm = length(direction);
    if !norm.is_finite() || norm <= 1e-9 || !target_m.is_finite() {
        return MIN_RADIUS;
    }
    let unit = direction.map(|v| v / norm);
    let reach = unit.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
    let wall = 1.0 / reach;
    let at = |r: f64| cartesian_distance_m(room, unit.map(|v| v * r));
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

/// The normalised distance a polar speaker states for `metres`: the exact
/// inverse of its reading in [`speaker_distance_m`].
fn polar_radius_for_metres(room: &RoomRatio, metres: f64) -> f64 {
    (metres / scale_of(room)).max(MIN_RADIUS)
}

/// The speaker editor's cartesian metre row: where the speaker stands, on
/// each axis.
pub fn speaker_metres(room: &RoomRatio, speaker: &Speaker) -> [f64; 3] {
    if is_cartesian(speaker) {
        adm_to_meters(room, position(speaker), scale_of(room))
    } else {
        position(speaker).map(|v| v * scale_of(room))
    }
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
    if !metres.is_finite() {
        return position(speaker)[axis];
    }
    if !is_cartesian(speaker) {
        return (metres / scale_m).clamp(-1.0, 1.0);
    }
    let mut target = adm_to_meters(room, position(speaker), scale_m);
    target[axis] = metres;
    meters_to_adm(room, target, scale_m)[axis]
}

/// How far from the listener, in metres, the speaker stands: a cartesian
/// one where the room places it, a polar one at the distance it states.
/// The polar metre field, and the distance the delay tools align.
pub fn speaker_distance_m(room: &RoomRatio, speaker: &Speaker) -> f64 {
    if is_cartesian(speaker) {
        cartesian_distance_m(room, position(speaker))
    } else {
        speaker.distance_m.max(MIN_RADIUS) * scale_of(room)
    }
}

/// The normalised polar distance at which the speaker, at its own azimuth
/// and elevation, stands `metres` from the listener: what the polar metre
/// field sends back as `distance`.
pub fn speaker_radius_for_metres(room: &RoomRatio, speaker: &Speaker, metres: f64) -> f64 {
    if !metres.is_finite() {
        return speaker.distance_m;
    }
    if !is_cartesian(speaker) {
        return polar_radius_for_metres(room, metres);
    }
    let (x, y, z) =
        omniphony_geometry::f64::from_spherical(speaker.azimuth_deg, speaker.elevation_deg, 1.0);
    radius_at_distance_m(room, [x, y, z], metres)
}

/// `computeAndApplySpeakerDelays`: the delay, in ms rounded to the µs, that
/// aligns each speaker with the farthest one, by where the renderer places
/// it.
pub fn aligned_speaker_delays_ms(room: &RoomRatio, speakers: &[Speaker]) -> Vec<f64> {
    let distances: Vec<f64> = speakers
        .iter()
        .map(|s| speaker_distance_m(room, s))
        .collect();
    aligned_delays_ms(&distances)
}

/// Where the delay → distance tool moves a speaker, in its own mode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpeakerPlacement {
    /// A cartesian speaker's new normalised position.
    Cartesian([f64; 3]),
    /// A polar speaker's new normalised distance, at its own angles.
    Polar(f64),
}

/// `adjustSpeakerDistancesFromDelays`: where each speaker should stand for
/// its delay to be the path it is short of the farthest speaker. A
/// cartesian speaker moves along its normalised line (so its direction in a
/// warped room may turn slightly, as before), held between the renderer's
/// minimum and the wall of the cube; a polar speaker keeps its mode and its
/// angles, and only its distance changes, since turning it cartesian would
/// have the renderer start warping it.
pub fn speaker_positions_for_delays(
    room: &RoomRatio,
    speakers: &[Speaker],
) -> Vec<SpeakerPlacement> {
    let reference = speakers
        .iter()
        .map(|s| speaker_distance_m(room, s))
        .fold(0.0, f64::max);
    speakers
        .iter()
        .map(|s| {
            let shortfall = s.delay_ms.max(0.0) / 1000.0 * SPEED_OF_SOUND_M_S;
            let target = reference - shortfall;
            if !is_cartesian(s) {
                return SpeakerPlacement::Polar(polar_radius_for_metres(room, target));
            }
            let adm = position(s);
            let norm = length(adm);
            // A speaker at the origin has no line, and is moved along +X as
            // the web's tool did.
            let unit = if norm > 1e-6 {
                adm.map(|v| v / norm)
            } else {
                [1.0, 0.0, 0.0]
            };
            let radius = radius_at_distance_m(room, unit, target);
            SpeakerPlacement::Cartesian(unit.map(|v| v * radius))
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

    const SCALE_906: f64 = 1.98;

    /// The room of #906: 3.96 m wide, 2.30 m to the front wall, 1.28 m to
    /// the rear, 2.00 m up, 1.07 m down; the scale is the half-width.
    fn room_906() -> RoomRatio {
        RoomRatio {
            width: 1.0,
            length: 2.30 / SCALE_906,
            height: 2.00 / SCALE_906,
            rear: 1.28 / SCALE_906,
            lower: 1.07 / SCALE_906,
            center_blend: 0.5,
            scale_m: SCALE_906,
            sphere: false,
            direct: false,
        }
    }

    fn speaker_json(adm: [f64; 3], az: f64, el: f64, dist: f64, mode: &str) -> Speaker {
        serde_json::from_value(serde_json::json!({
            "id": "S",
            "x": adm[0],
            "y": adm[1],
            "z": adm[2],
            "azimuthDeg": az,
            "elevationDeg": el,
            "distanceM": dist,
            "coordMode": mode,
        }))
        .unwrap()
    }

    /// A cartesian speaker at `adm`, its polar form derived as the renderer
    /// derives it from a cartesian edit.
    fn cartesian(adm: [f64; 3]) -> Speaker {
        let (az, el, dist) =
            omniphony_geometry::f64::hydrate_from_cartesian(adm[0], adm[1], adm[2]);
        speaker_json(adm, az, el, dist, "cartesian")
    }

    /// A polar speaker, its position hydrated as the renderer hydrates it.
    fn polar(az: f64, el: f64, dist: f64) -> Speaker {
        let (x, y, z) = omniphony_geometry::f64::hydrate_from_spherical(az, el, dist);
        speaker_json([x, y, z], az, el, dist, "polar")
    }

    fn close(got: f64, want: f64, tol: f64) {
        assert!((got - want).abs() < tol, "got {got}, expected {want}");
    }

    const FL_906: [f64; 3] = [-0.606_060_6, 1.0, 0.0];

    #[test]
    fn the_906_front_left_speaker_reads_its_room_distances() {
        let r = room_906();
        let fl = cartesian(FL_906);
        let m = speaker_metres(&r, &fl);
        close(m[0], -1.20, 1e-6);
        // `adm * scale_m` gave 1.98 m: the front wall is 2.30 m away.
        close(m[1], 2.30, 1e-9);
        close(m[2], 0.0, 1e-12);
        // A speaker on the floor of the lower half, at the rear wall.
        let low_rear = speaker_metres(&r, &cartesian([0.0, -1.0, -1.0]));
        close(low_rear[1], -1.28, 1e-9);
        close(low_rear[2], -1.07, 1e-9);
        close(
            speaker_distance_m(&r, &fl),
            (1.2_f64 * 1.2 + 2.3 * 2.3).sqrt(),
            1e-6,
        );
    }

    #[test]
    fn a_cartesian_speaker_halfway_is_bent_by_the_depth_warp() {
        // The cubic of `map_depth`, written out: through 0 and the front
        // ratio, with the blended slope at the listener.
        let r = room_906();
        let center = r.rear + (r.length - r.rear) * r.center_blend;
        let cubic = |t: f64| {
            (center - r.length) * t * t * t + 2.0 * (r.length - center) * t * t + center * t
        };
        let m = speaker_metres(&r, &cartesian([0.0, 0.5, 0.0]));
        close(m[1], cubic(0.5) * SCALE_906, 1e-9);
        // Not the straight line from the listener to the wall.
        assert!((m[1] - 0.5 * 2.30).abs() > 0.01, "{m:?}");
    }

    #[test]
    fn a_polar_speaker_is_read_as_it_states_itself() {
        // The renderer does not warp a polar entry: at distance 1 it stands
        // 1.98 m away ahead and behind alike, whatever the walls.
        let r = room_906();
        for az in [0.0, 180.0, -30.0] {
            close(
                speaker_distance_m(&r, &polar(az, 0.0, 1.0)),
                SCALE_906,
                1e-9,
            );
        }
        let ahead = polar(0.0, 0.0, 0.8);
        close(speaker_metres(&r, &ahead)[1], 0.8 * SCALE_906, 1e-9);
        // Typing its own distance back does not move it.
        close(
            speaker_radius_for_metres(&r, &ahead, 0.8 * SCALE_906),
            0.8,
            1e-12,
        );
        close(
            speaker_radius_for_metres(&r, &ahead, 0.0),
            MIN_RADIUS,
            1e-12,
        );
        // Stated past the cube, it is read at the distance it states, and
        // that distance typed back is the one it keeps.
        let past = polar(30.0, 0.0, 1.5);
        close(speaker_distance_m(&r, &past), 1.5 * SCALE_906, 1e-12);
        close(
            speaker_radius_for_metres(&r, &past, 1.5 * SCALE_906),
            1.5,
            1e-12,
        );
    }

    #[test]
    fn a_value_that_is_not_a_number_moves_nothing() {
        let r = room_906();
        let c = cartesian([-0.4, 0.3, -0.2]);
        let p = polar(30.0, 10.0, 0.7);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for axis in 0..3 {
                assert_eq!(
                    speaker_axis_from_metres(&r, &c, axis, bad),
                    position(&c)[axis]
                );
                assert_eq!(
                    speaker_axis_from_metres(&r, &p, axis, bad),
                    position(&p)[axis]
                );
            }
            assert_eq!(speaker_radius_for_metres(&r, &c, bad), c.distance_m);
            assert_eq!(speaker_radius_for_metres(&r, &p, bad), 0.7);
        }
    }

    #[test]
    fn a_metre_typed_into_one_axis_comes_back_on_that_axis_alone() {
        let r = room_906();
        let s = cartesian([-0.4, 0.3, -0.2]);
        for (axis, metres) in [(0, -0.9), (1, 1.70), (1, -1.0), (2, 1.5), (2, -0.6)] {
            let value = speaker_axis_from_metres(&r, &s, axis, metres);
            let mut moved = position(&s);
            moved[axis] = value;
            close(speaker_metres(&r, &cartesian(moved))[axis], metres, 1e-6);
        }
        // 1.70 m to the front is not 1.70 / 1.98 normalised in this room.
        let y = speaker_axis_from_metres(&r, &s, 1, 1.70);
        assert!((y - 1.70 / SCALE_906).abs() > 0.05, "y = {y}");
        // A position read and written back unchanged does not move.
        let at = position(&s);
        for (axis, m) in speaker_metres(&r, &s).into_iter().enumerate() {
            close(speaker_axis_from_metres(&r, &s, axis, m), at[axis], 1e-6);
        }
        // A polar speaker's axes are its own, unwarped.
        let p = polar(0.0, 0.0, 0.5);
        close(
            speaker_axis_from_metres(&r, &p, 1, 1.70),
            1.70 / SCALE_906,
            1e-12,
        );
    }

    #[test]
    fn a_cartesian_distance_in_metres_lands_at_that_distance() {
        let r = room_906();
        for (adm, target) in [
            ([0.0, 1.0, 0.0], 1.5),
            ([-0.5, 0.5, 0.3], 1.8),
            ([0.3, -0.8, -0.4], 1.0),
            ([0.0, 0.0, 1.0], 1.2),
        ] {
            let s = cartesian(adm);
            let radius = speaker_radius_for_metres(&r, &s, target);
            let (x, y, z) =
                omniphony_geometry::f64::from_spherical(s.azimuth_deg, s.elevation_deg, radius);
            close(speaker_distance_m(&r, &cartesian([x, y, z])), target, 1e-6);
        }
        // Straight ahead, 1.5 m is not 1.5 / 1.98 normalised.
        let ahead = cartesian([0.0, 1.0, 0.0]);
        let radius = speaker_radius_for_metres(&r, &ahead, 1.5);
        assert!((radius - 1.5 / SCALE_906).abs() > 0.05, "{radius}");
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
        // front wall 2.30 m, so 0.294 m of path, 0.858 ms. Read as the
        // normalised radius times the scale, it was 0.335 m, 0.977 ms.
        let r = room_906();
        let delays =
            aligned_speaker_delays_ms(&r, &[cartesian(FL_906), cartesian([0.0, 1.0, 0.0])]);
        assert_eq!(delays[0], 0.0);
        close(
            delays[1],
            ((1.2_f64 * 1.2 + 2.3 * 2.3).sqrt() - 2.3) / SPEED_OF_SOUND_M_S * 1000.0,
            1e-3,
        );
        // Polar speakers all at distance 1 are all as far: no delay, front
        // or back, whatever the walls.
        let ring = [
            polar(0.0, 0.0, 1.0),
            polar(110.0, 0.0, 1.0),
            polar(180.0, 0.0, 1.0),
        ];
        assert_eq!(aligned_speaker_delays_ms(&r, &ring), vec![0.0; 3]);
    }

    #[test]
    fn delays_move_speakers_back_to_the_distance_they_stand_for() {
        let r = room_906();
        // The second speaker is moved back, towards the front wall it can
        // still reach along its own line; the third is polar.
        let mut speakers = vec![
            cartesian(FL_906),
            cartesian([0.2, 0.9, 0.1]),
            polar(-110.0, 0.0, 0.9),
        ];
        speakers[1].delay_ms = 1.0;
        speakers[2].delay_ms = 2.0;
        let placed = speaker_positions_for_delays(&r, &speakers);
        // The farthest speaker stays where it is.
        let SpeakerPlacement::Cartesian(first) = placed[0] else {
            panic!("{:?}", placed[0]);
        };
        for (got, want) in first.iter().zip(FL_906) {
            close(*got, want, 1e-9);
        }
        let SpeakerPlacement::Cartesian(second) = placed[1] else {
            panic!("{:?}", placed[1]);
        };
        // The polar speaker keeps its mode and its angles.
        let SpeakerPlacement::Polar(third) = placed[2] else {
            panic!("{:?}", placed[2]);
        };
        // Round trip through the room: the delays computed from where the
        // speakers land are the delays that were asked for.
        let landed = [
            cartesian(first),
            cartesian(second),
            polar(-110.0, 0.0, third),
        ];
        assert_eq!(aligned_speaker_delays_ms(&r, &landed), vec![0.0, 1.0, 2.0]);
        // Along the speaker's own line.
        let a = position(&speakers[1]);
        let cross = [
            a[1] * second[2] - a[2] * second[1],
            a[2] * second[0] - a[0] * second[2],
            a[0] * second[1] - a[1] * second[0],
        ];
        assert!(
            length(cross) < 1e-9,
            "{a:?} moved off its line to {second:?}"
        );
        // Polar speakers stated past the cube align on their stated
        // distances too, and land on them.
        let mut stated = vec![polar(30.0, 0.0, 1.5), polar(-30.0, 0.0, 1.0)];
        stated[1].delay_ms = 0.5;
        let placed_stated = speaker_positions_for_delays(&r, &stated);
        let SpeakerPlacement::Polar(kept) = placed_stated[0] else {
            panic!("{:?}", placed_stated[0]);
        };
        close(kept, 1.5, 1e-12);
        let SpeakerPlacement::Polar(moved) = placed_stated[1] else {
            panic!("{:?}", placed_stated[1]);
        };
        assert_eq!(
            aligned_speaker_delays_ms(&r, &[polar(30.0, 0.0, 1.5), polar(-30.0, 0.0, moved)]),
            vec![0.0, 0.5]
        );
        // A delay longer than the room puts a speaker at the minimum
        // radius, not behind the listener.
        speakers[1].delay_ms = 1000.0;
        speakers[2].delay_ms = 1000.0;
        let placed = speaker_positions_for_delays(&r, &speakers);
        let SpeakerPlacement::Cartesian(near) = placed[1] else {
            panic!("{:?}", placed[1]);
        };
        close(length(near), MIN_RADIUS, 1e-12);
        assert!(near[1] > 0.0, "{near:?}");
        assert_eq!(placed[2], SpeakerPlacement::Polar(MIN_RADIUS));
        // A speaker with no delay is moved out to the farthest one's
        // 2.594 m; straight ahead the front wall is 2.30 m away, and it
        // stops there.
        let ahead = [cartesian(FL_906), cartesian([0.0, 0.2, 0.0])];
        assert_eq!(
            speaker_positions_for_delays(&r, &ahead)[1],
            SpeakerPlacement::Cartesian([0.0, 1.0, 0.0])
        );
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
