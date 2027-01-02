//! The loudness correction for a dialogue level assumed of a stream that
//! states none, on both outputs.

use super::*;
use crate::live_params::OutputMode;

/// 10 ms of a steady object, the same whatever the correction.
fn block(r: &mut SpatialRenderer) -> Vec<f32> {
    let event = SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: None,
        position: Some([0.3, 0.8, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    };
    r.render_frame(&[0.25; 480], 1, &[event], Vec::new(), false)
        .unwrap()
        .samples
}

fn peak(block: &[f32]) -> f32 {
    block.iter().fold(0.0, |m, s| m.max(s.abs()))
}

#[test]
fn an_assumed_level_stands_in_only_for_one_the_stream_does_not_state() {
    for mode in [OutputMode::SpeakerArray, OutputMode::Binaural] {
        let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
        let control = r.renderer_control();
        control.live.write().binaural.output_mode = mode;
        // Past the first blocks, where the output builds up.
        let plain = peak(&(0..8).fold(Vec::new(), |_, _| block(&mut r)));
        assert!(plain > 1e-3, "nothing to compare");

        // (loudness, assumed level, stated level) and the gain expected.
        for (loudness, assumed, stated, expected_db) in [
            (true, None, None, 0.0),
            (true, None, Some(-21), -10.0),
            (true, Some(-27.0), Some(-21), -10.0),
            (true, Some(-27.0), None, -4.0),
            (true, Some(-20.0), None, -11.0),
            (true, Some(-20.0), Some(-31), 0.0),
            (false, Some(-20.0), None, 0.0),
            (true, Some(-20.0), None, -11.0),
            (true, None, None, 0.0),
        ] {
            match stated {
                Some(level) => r.set_loudness(level),
                None => _ = r.clear_loudness(),
            }
            {
                let options = &mut control.live.write().options;
                options.use_loudness = loudness;
                options.assume_dialogue_level = assumed.is_some();
                options.assumed_dialogue_level_db = assumed.unwrap_or(-27.0);
            }
            let got_db = linear_to_db(peak(&block(&mut r)) / plain);
            assert!((got_db - expected_db).abs() < 1e-3, "{got_db} dB");
        }
    }
}
