//! Format-agnostic mapping from decoded spatial metadata to the renderer's
//! per-channel events. Shared by the engine and the CLI host.

use crate::events::{Configuration, Event};
use crate::osc::ObjectMeta;
use bridge_api::{RChannelGain, RChannelLabel, RCoordinateFormat};
use renderer::spatial_renderer::SpatialChannelEvent;

use std::collections::HashMap;
use std::fmt::Write;

/// Wrap an azimuth in degrees into `[-180, 180]`.
pub use omniphony_geometry::f32::normalize_deg as normalize_azimuth_deg;

/// Raw, unconverted position `[x, y, z]` exactly as the event carries it (no
/// coordinate-format conversion). Used for OSC object broadcast, where the
/// coordinate format is sent alongside the values.
pub fn event_pos_raw(event: &Event) -> Option<[f64; 3]> {
    let p = event.pos()?;
    if p.len() < 3 {
        return None;
    }
    Some([p[0], p[1], p[2]])
}

/// Start a new segment — a `is_new_segment` frame, or a bridge that reset
/// (sync loss, seek) — for the renderer and the OSC clients, the same way in
/// every host: the renderer drops its per-object and ramp state (live params
/// stay), and OSC clients are told the content changed and get every object
/// again on the next frame, so a smaller new layout does not leave the
/// previous one's objects behind (7.1 → 5.1). Where the sound breaks off (the
/// bridge reset), the host also calls
/// [`SpatialRenderer::reset_runtime_state`](renderer::spatial_renderer::SpatialRenderer::reset_runtime_state).
///
/// The host resets its own per-stream state alongside (planners, object
/// declarations, the dialogue-normalisation latch, …).
pub fn begin_segment(
    renderer: &renderer::spatial_renderer::SpatialRenderer,
    osc: Option<&mut crate::osc::OscSender>,
) {
    renderer.begin_segment();
    if let Some(osc) = osc {
        osc.bump_content_generation();
        osc.request_full_object_resend();
    }
}

/// Legacy 0-9 bed ids of the fixed channels, in PCM order, stopping at the
/// first object channel. EXPORT-order helper only (file-output bed
/// conformance keeps the fixed 10-slot layout); rendering uses the channel
/// plan instead.
pub fn derive_bed_indices(channel_labels: &[RChannelLabel]) -> Vec<usize> {
    channel_labels
        .iter()
        .take_while(|l| **l != RChannelLabel::Object)
        .map(|l| renderer::speaker_layout::legacy_bed_id(*l).unwrap_or(usize::MAX))
        .collect()
}

/// Build the OSC broadcast objects for the dynamic objects of one metadata
/// payload (fixed channels are displayed separately, from the channel plan —
/// see `virtual_bed::build_fixed_channel_objects`). Objects report their raw
/// event position in the bridge's coordinate format, named from the
/// accumulated `object_names` map (falling back to `Obj_<id>`).
///
/// `ids` is left holding each entry's object id, and `objects` the entries,
/// which are returned: what it held past them stays, for its strings to serve
/// a later payload.
///
/// One entry per object id, in order of first appearance: a payload may carry
/// several timed events for the same object (IAMF hands one position every
/// 256 samples), and the broadcast shows where each object ends up — the last
/// event wins, the fields it leaves out keep the earlier event's values.
pub fn build_object_metas<'a>(
    conf: &Configuration,
    coordinate_format: RCoordinateFormat,
    object_names: &HashMap<u32, String>,
    ids: &mut Vec<u32>,
    objects: &'a mut Vec<ObjectMeta>,
) -> &'a [ObjectMeta] {
    let coord_mode = match coordinate_format {
        RCoordinateFormat::Cartesian => "cartesian",
        RCoordinateFormat::Polar => "polar",
    };
    ids.clear();
    for event in &conf.events {
        let Some(id) = event.id() else {
            continue;
        };
        if let Some(slot) = ids.iter().position(|&seen| seen == id) {
            let object = &mut objects[slot];
            if let Some([x, y, z]) = event_pos_raw(event) {
                (object.x, object.y, object.z) = (x as f32, y as f32, z as f32);
            }
            if let Some(gain_db) = event.gain_db() {
                object.gain = f32::from(gain_db);
            }
            if let Some(s) = event.size() {
                object.size = [s[0] as f32, s[1] as f32, s[2] as f32];
            }
            continue;
        }
        let slot = ids.len();
        ids.push(id);
        let (mut name, mut mode, mut label) = match objects.get_mut(slot) {
            Some(before) => (
                std::mem::take(&mut before.name),
                std::mem::take(&mut before.coord_mode),
                std::mem::take(&mut before.label),
            ),
            None => Default::default(),
        };
        let known = object_names.get(&id).map_or("", String::as_str);
        crate::osc::set_text(&mut name, known);
        if !object_names.contains_key(&id) {
            // (Writing to a string does not fail.)
            _ = write!(name, "Obj_{id}");
        }
        mode.clear();
        mode.push_str(coord_mode);
        label.clear();
        let [x, y, z] = event_pos_raw(event).unwrap_or([0.0; 3]);
        let object = ObjectMeta {
            name,
            x: x as f32,
            y: y as f32,
            z: z as f32,
            coord_mode: mode,
            direct_speaker_index: None,
            gain: event
                .gain_db()
                .map_or(renderer::spatial_renderer::GAIN_DB_NEG_INF, f32::from),
            priority: 0.0,
            size: event
                .size()
                .map(|s| [s[0] as f32, s[1] as f32, s[2] as f32])
                .unwrap_or([0.0, 0.0, 0.0]),
            fixed: false,
            label,
            // Carried by the stream, not synthesized here.
            kind: crate::object_gen::ObjectKind::Dynamic,
            // The renderer's to say (`StreamState::refresh_still`).
            still: false,
        };
        match objects.get_mut(slot) {
            Some(before) => *before = object,
            None => objects.push(object),
        }
    }
    &objects[..ids.len()]
}

/// Resolve an event's position to ADM Cartesian `[x, y, z]`, converting from the
/// bridge's declared coordinate format. Returns `None` when the event carries no
/// position (e.g. a bed channel or a gain-only update).
pub fn event_pos_as_adm_cartesian(
    coordinate_format: RCoordinateFormat,
    event: &Event,
) -> Option<[f64; 3]> {
    let p = event.pos()?;
    if p.len() < 3 {
        return None;
    }

    match coordinate_format {
        RCoordinateFormat::Cartesian => Some([p[0], p[1], p[2]]),
        RCoordinateFormat::Polar => {
            let az = normalize_azimuth_deg(p[0] as f32);
            let el = (p[1] as f32).clamp(-90.0, 90.0);
            let dist = (p[2] as f32).max(0.0);
            let (x, y, z) = renderer::spatial_vbap::spherical_to_adm(az, el, dist);
            Some([x as f64, y as f64, z as f64])
        }
    }
}

/// Build the renderer's per-channel events from one metadata payload and append
/// them to `out`.
///
/// Object events map to their PCM channel through the cached
/// `object_channels` declaration (events for undeclared ids are skipped);
/// `channel_gains` yields one gain/ramp-only event per listed fixed channel.
///
/// `sample_pos` is the payload's own (`RMetadataFrame::sample_pos`): the first
/// sample of the frame it comes with, on the bridge's clock. Each event's
/// sample, on that clock too, is handed to the renderer as an offset from it,
/// which is how the renderer dates events (`SpatialChannelEvent::sample_pos`);
/// one before it is due at once. A bed gain is due on the frame's first
/// sample.
///
/// `bed_trims` is the virtual bed's per-fixed-channel trim (dB, indexed by
/// channel, from [`crate::virtual_bed::FixedChannelPlanner::fixed_trims`]),
/// summed onto each stream channel gain. The stream re-stamps the bed gains on
/// every metadata frame; without the sum it would silently undo the trim the
/// plan events carried. A stream gain of −128 is the −inf sentinel and is
/// passed through untouched (and the saturating sum bottoms out there too).
pub fn build_spatial_channel_events(
    conf: &Configuration,
    coordinate_format: RCoordinateFormat,
    object_channels: &[(u32, usize)],
    channel_gains: &[RChannelGain],
    bed_trims: &[f32],
    sample_pos: u64,
    ramp_duration: u32,
    out: &mut Vec<SpatialChannelEvent>,
) {
    for gain in channel_gains {
        let trim = bed_trims.get(gain.channel as usize).copied().unwrap_or(0.0);
        let gain_db = if gain.gain_db == i8::MIN {
            renderer::spatial_renderer::GAIN_DB_NEG_INF
        } else {
            (f32::from(gain.gain_db) + trim).max(renderer::spatial_renderer::GAIN_DB_NEG_INF)
        };
        out.push(SpatialChannelEvent {
            channel_idx: gain.channel as usize,
            is_bed: true,
            gain_db: Some(gain_db),
            ramp_length: Some(ramp_duration),
            size: None,
            position: None,
            sample_pos: Some(0),
            object_id: None,
        });
    }

    for event in &conf.events {
        let Some(object_id) = event.id() else {
            continue;
        };
        let Some(&(_, channel_idx)) = object_channels.iter().find(|(id, _)| *id == object_id)
        else {
            continue;
        };
        out.push(SpatialChannelEvent {
            channel_idx,
            is_bed: false,
            gain_db: event.gain_db().map(f32::from),
            ramp_length: event.ramp_length(),
            size: event
                .size()
                .map(|s| [s[0] as f32, s[1] as f32, s[2] as f32]),
            position: event_pos_as_adm_cartesian(coordinate_format, event),
            sample_pos: event.sample_pos().map(|at| at.saturating_sub(sample_pos)),
            object_id: Some(object_id),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_api::RChannelLabel::*;

    fn labels_5_1_2_plus_objects() -> Vec<RChannelLabel> {
        vec![L, R, C, LFE, Ls, Rs, Object, Object]
    }

    #[test]
    fn derive_bed_indices_maps_labels_and_stops_at_objects() {
        assert_eq!(
            derive_bed_indices(&labels_5_1_2_plus_objects()),
            vec![0, 1, 2, 3, 4, 5]
        );
        // A fixed label outside the legacy scheme keeps its slot unroutable.
        assert_eq!(derive_bed_indices(&[L, Tbl, R]), vec![0, usize::MAX, 1]);
    }

    #[test]
    fn channel_events_route_objects_through_the_declaration() {
        let mut event = Event::with_id(11);
        event.set_pos([0.5, 0.5, 0.0]);
        let conf = Configuration::new(vec![event, Event::with_id(99)]);
        let object_channels = [(11u32, 6usize)];
        let gains = [bridge_api::RChannelGain {
            channel: 2,
            gain_db: -3,
        }];

        let mut out = Vec::new();
        build_spatial_channel_events(
            &conf,
            RCoordinateFormat::Cartesian,
            &object_channels,
            &gains,
            &[],
            480,
            32,
            &mut out,
        );

        // One bed-gain event + one object event; the undeclared id 99 is skipped.
        assert_eq!(out.len(), 2);
        assert!(out[0].is_bed);
        assert_eq!(out[0].channel_idx, 2);
        assert_eq!(out[0].gain_db, Some(-3.0));
        assert_eq!(out[0].ramp_length, Some(32));
        assert_eq!(
            out[0].sample_pos,
            Some(0),
            "a bed gain is due on the frame's first sample"
        );
        assert!(!out[1].is_bed);
        assert_eq!(out[1].channel_idx, 6);
    }

    /// The renderer dates an event from the first sample of the frame it
    /// comes with: the payload's own sample position, on the bridge's clock
    /// like the event's. One dated before the frame is due at once; one
    /// without a date stays undated.
    #[test]
    fn object_events_are_dated_from_their_frames_first_sample() {
        let dated = |id: u32, at: Option<u64>| {
            let mut event = Event::with_id(id);
            event.set_pos([0.5, 0.5, 0.0]);
            if let Some(at) = at {
                event.set_sample_pos(at);
            }
            event
        };
        let conf = Configuration::new(vec![
            dated(10, Some(96_000)),
            dated(11, Some(96_000 + 688)),
            dated(12, Some(96_000 + 2_000)),
            dated(13, Some(95_000)),
            dated(14, None),
        ]);
        let object_channels: Vec<(u32, usize)> = (10..15).map(|id| (id, id as usize - 4)).collect();

        let mut out = Vec::new();
        build_spatial_channel_events(
            &conf,
            RCoordinateFormat::Cartesian,
            &object_channels,
            &[],
            &[],
            96_000,
            0,
            &mut out,
        );

        let offsets: Vec<_> = out.iter().map(|e| e.sample_pos).collect();
        assert_eq!(
            offsets,
            [Some(0), Some(688), Some(2_000), Some(0), None],
            "on the frame's first sample, inside it, past it, before it, undated"
        );
    }

    #[test]
    fn bed_trims_sum_onto_the_stream_channel_gains() {
        // The stream re-stamps the bed gains on every metadata frame; the bed
        // trim must combine with them, not lose to them. −128 is the stream's
        // −inf sentinel: a trim cannot raise a channel the stream silenced.
        let conf = Configuration::new(Vec::new());
        let gains = [
            bridge_api::RChannelGain {
                channel: 0,
                gain_db: -3,
            },
            bridge_api::RChannelGain {
                channel: 1,
                gain_db: i8::MIN,
            },
            // Beyond the trims slice: untouched.
            bridge_api::RChannelGain {
                channel: 5,
                gain_db: 2,
            },
        ];
        let trims = [-6.0f32, -6.0, 0.0, 0.0];

        let mut out = Vec::new();
        build_spatial_channel_events(
            &conf,
            RCoordinateFormat::Cartesian,
            &[],
            &gains,
            &trims,
            0,
            0,
            &mut out,
        );

        assert_eq!(out[0].gain_db, Some(-9.0), "stream −3 + trim −6");
        assert_eq!(
            out[1].gain_db,
            Some(renderer::spatial_renderer::GAIN_DB_NEG_INF),
            "−inf stays −inf"
        );
        assert_eq!(out[2].gain_db, Some(2.0), "no trim entry → unchanged");
    }

    #[test]
    fn object_metas_report_named_objects_with_raw_positions() {
        let mut event = Event::with_id(10);
        event.set_pos([0.1, 0.2, 0.3]);
        event.set_gain_db(-3);
        let conf = Configuration::new(vec![event]);
        let names = HashMap::from([(10, "Music".to_string())]);

        let mut kept = Vec::new();
        let metas = build_object_metas(
            &conf,
            RCoordinateFormat::Cartesian,
            &names,
            &mut Vec::new(),
            &mut kept,
        );

        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].name, "Music");
        assert_eq!(metas[0].direct_speaker_index, None);
        assert_eq!(metas[0].gain, -3.0);
        assert!((metas[0].x - 0.1).abs() < 1e-6);
    }

    #[test]
    fn timed_events_of_one_object_make_one_object_at_its_last_position() {
        let at = |id, x| {
            let mut event = Event::with_id(id);
            event.set_pos([x, 1.0, 0.0]);
            event
        };
        // Two objects, three positions each, as IAMF hands them out.
        let conf = Configuration::new(vec![
            at(4, 0.1),
            at(7, -0.1),
            at(4, 0.2),
            at(7, -0.2),
            at(4, 0.3),
            at(7, -0.3),
        ]);

        let mut kept = Vec::new();
        let metas = build_object_metas(
            &conf,
            RCoordinateFormat::Cartesian,
            &HashMap::new(),
            &mut Vec::new(),
            &mut kept,
        );

        let names: Vec<_> = metas.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Obj_4", "Obj_7"]);
        assert!((metas[0].x - 0.3).abs() < 1e-6);
        assert!((metas[1].x + 0.3).abs() < 1e-6);
    }

    #[test]
    fn unnamed_objects_fall_back_to_their_id() {
        let conf = Configuration::new(vec![Event::with_id(12)]);
        let mut kept = Vec::new();
        let metas = build_object_metas(
            &conf,
            RCoordinateFormat::Cartesian,
            &HashMap::new(),
            &mut Vec::new(),
            &mut kept,
        );
        assert_eq!(metas[0].name, "Obj_12");
    }
}
