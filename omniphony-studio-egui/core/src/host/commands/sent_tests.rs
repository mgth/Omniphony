//! What each command gives the renderer: the address, the types and the
//! values that come out of the control queue, in order. How a command is put
//! together may change; nothing of this may, unless the wire does.
//!
//! An address is written as what follows `/omniphony/control/`, and not taken
//! from the contract crate: the wrong constant in a command has to show here.
//! A slip in one of these fails its test, where in a command it would match
//! nothing and say nothing, which is what the contract's own check is for.
//!
//! Every command is given to a renderer that checks guards, and each message
//! is checked to be stamped for it: whatever went round `ControlTx::send`
//! would not be. The refused values come with the accepted ones: what is not
//! listed was not sent.
//!
//! Not here, being private to `orender` and tested there: the `quit` sent to a
//! renderer this Studio launched (on unix) and to one that is not the service.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use serde_json::json;

use super::gain::TestAsk;
use super::tests::{announce_guarding, announce_nothing, refuse_as_stale, state_with_outbox};
use super::*;
use crate::host::channels::{Family, PlacementMode};
use crate::host::config::OscConfig;
use crate::host::services::{speaker_test, test_stops};
use crate::model::app_state::{MirrorAxes, RenderBridges, RoomRatio, SourceBounds};
use crate::model::binaural::{OutputMode, TrackingSource};
use crate::osc::issued::Issued;
use crate::osc::{Outbox, Setting};

/// One command of the queue, as a line.
fn line(control: &Control) -> String {
    let message = |address: &str, args: &[OscType]| {
        let address = address
            .strip_prefix("/omniphony/control/")
            .unwrap_or_else(|| panic!("no control: {address}"));
        let args: Vec<String> = args.iter().map(|arg| format!("{arg:?}")).collect();
        format!("{address} {}", args.join(" "))
            .trim_end()
            .to_owned()
    };
    match control {
        Control::Send { address, args } => message(address, args),
        Control::SendUpload {
            first,
            address,
            args,
            bytes,
            ..
        } => format!("[first {first}, {bytes} bytes] {}", message(address, args)),
        Control::Reconnect { request, target } => format!("[reconnect {request}] {target}"),
        Control::SetMetering { enabled } => format!("[metering {enabled}]"),
        Control::SetPlayoutSync { enabled } => format!("[playout sync {enabled}]"),
        other => panic!("no command here gives {other:?}"),
    }
}

/// What is in the queue, each checked to be stamped `issued`.
fn queued(rx: &Outbox, issued: Issued) -> Vec<String> {
    std::iter::from_fn(|| rx.next())
        .map(|queued| {
            let line = line(&queued.control);
            assert_eq!(queued.issued, issued, "{line}");
            line
        })
        .collect()
}

/// A renderer that checks guards, and the stamp of what is given to it.
fn guarding() -> (SharedState, Outbox, Issued) {
    let (state, rx) = state_with_outbox(Arc::new(|| {}));
    announce_guarding(&state, 7, 3);
    let issued = state.osc_tx.issued();
    assert!(matches!(issued, Issued::Guarded(_)));
    (state, rx, issued)
}

/// `give` gives exactly `expected`, one message a line.
fn gives(give: impl FnOnce(&SharedState), expected: &str) {
    let (state, rx, issued) = guarding();
    give(&state);
    let expected: Vec<&str> = expected
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(queued(&rx, issued), expected);
}

#[test]
fn app() {
    gives(
        |s| {
            app::set_metering_enabled(s, true);
            app::set_playout_sync(s, true);
            app::set_playout_sync(s, false);
            app::set_meter_rate_hz(s, 30.0);
            app::control_osc_metering(s, 0).unwrap();
            // A test still playing is stopped where it plays.
            speaker_test::start(s, 1, 0.0, "test_only".into(), "hold");
            app::connect_to(s, "192.0.2.10", 9001).unwrap();
            let config = OscConfig {
                host: "[192.0.2.11]".into(),
                osc_rx_port: 9002,
                osc_metering_enabled: true,
                ..app::get_osc_config(s)
            };
            app::save_osc_config(s, config).unwrap();
        },
        r#"
            [metering true]
            [playout sync true]
            [playout sync false]
            metering/rate_hz Float(30.0)
            [metering false]
            speaker_test Int(1) Float(1.0) String("test_only")
            speaker_test Int(-1) Float(0.0) String("test_only")
            [reconnect 1] 192.0.2.10:9001
            [metering true]
            [reconnect 2] 192.0.2.11:9002
        "#,
    );
}

#[test]
fn audio() {
    gives(
        |s| {
            audio::control_audio_sample_rate(s, 48000);
            audio::control_audio_sample_rate(s, -1);
            audio::set_sample_rate(s, u32::MAX);
            audio::set_output_device(s, " hw:1 ".into());
            audio::set_output_file(s, " out.wav ".into());
            audio::set_output_file(s, String::new());
            audio::control_audio_output_backend(s, " pipewire ".into());
            audio::control_audio_output_file_format(s, " wav ".into());
            audio::refresh_output_devices(s);
        },
        r#"
            audio/sample_rate Int(48000)
            audio/sample_rate Int(0)
            audio/sample_rate Int(2147483647)
            audio/output_device String("hw:1")
            audio/output_file String("out.wav")
            audio/output_backend String("pipewire")
            audio/output_file_format String("wav")
            audio/output_devices/refresh
        "#,
    );
}

#[test]
fn binaural() {
    gives(
        |s| {
            binaural::select_output_mode(s, OutputMode::BinauralCascaded);
            binaural::control_output_mode(s, " Speaker ".into());
            binaural::control_output_mode(s, "other".into());
            binaural::control_binaural_mode(s, "DIRECT".into());
            binaural::control_binaural_mode(s, "other".into());
            binaural::control_ear_gain(s, 1, 9.0);
            binaural::control_ear_gain(s, 2, 1.0);
            binaural::control_ear_gain(s, 0, f32::NAN);
            binaural::control_ear_mute(s, 0, true);
            binaural::control_ear_mute(s, 1, false);
            binaural::control_ear_mute(s, 2, true);
            binaural::control_hrir_source(s, " synthetic ".into());
            binaural::choose_hrir_source(s, "saf".into());
            binaural::control_brir_file(s, " /rooms/a.sofa ");
            binaural::control_brir_head_tracking(s, None);
            binaural::control_brir_head_tracking(s, Some(true));
            binaural::control_brir_head_tracking(s, Some(false));
            binaural::control_brir_max_length(s, 11.0);
            binaural::control_brir_room_level(s, -40.0);
            binaural::control_brir_tail_floor(s, 1.0);
            binaural::control_binaural_unit_scale(s, 0.0);
            binaural::control_binaural_head_radius(s, 0.5);
            binaural::control_binaural_reflections_enabled(s, 7);
            binaural::control_binaural_reflections_level(s, 0.25);
            binaural::control_binaural_reflections_wall_cutoff(s, 5.0);
            binaural::control_binaural_reflections_room(s, "width".into(), 4.0);
            binaural::control_binaural_reflections_room(s, "depth".into(), 0.0);
            binaural::control_binaural_reflections_room(s, "height".into(), 99.0);
            binaural::control_binaural_reflections_room(s, "other".into(), 4.0);
            binaural::control_binaural_reverb_enabled(s, 0);
            binaural::control_binaural_reverb_level(s, 2.0);
            binaural::control_binaural_reverb_rt60(s, 0.5);
            binaural::control_binaural_reverb_size(s, 3.0);
            binaural::control_binaural_reverb_rt60_low_ratio(s, 1.5);
            binaural::control_binaural_reverb_rt60_high_ratio(s, 0.75);
            binaural::control_binaural_diffuse_field_eq(s, 1);
            binaural::control_binaural_sphere_coordinates(s, true);
            binaural::control_binaural_air_absorption(s, 1);
            binaural::control_head_calibrate(s, "front".into());
            binaural::control_head_recenter(s);
            binaural::control_head_tracking_address(s, " /b/rotation ".into());
            binaural::control_head_tracking_format(s, " Quat ".into());
            binaural::control_head_tracking_format(s, "other".into());
            binaural::control_head_tracking_smoothing(s, 1.0);
            binaural::control_head_tracking_invert(s, 1);
            binaural::control_head_tracking_source(s, TrackingSource::Nx);
            assert!(binaural::control_head_tracking_sony_port(s, "5000"));
            assert!(!binaural::control_head_tracking_sony_port(s, "0"));
        },
        r#"
            output_mode String("binaural")
            binaural_mode String("cascaded")
            output_mode String("speaker")
            binaural_mode String("direct")
            binaural/ear_gain Int(1) Float(4.0)
            binaural/ear_mute Int(0) Int(1)
            binaural/ear_mute Int(1) Int(0)
            binaural/hrir_source String("synthetic")
            binaural/hrir_source String("saf")
            binaural/hrir_source String("brir:/rooms/a.sofa")
            binaural/brir/head_tracking String("auto")
            binaural/brir/head_tracking Int(1)
            binaural/brir/head_tracking Int(0)
            binaural/brir/max_length Float(10.0)
            option String("brir_room_level_db") Float(-30.0)
            binaural/brir/tail_floor Float(20.0)
            binaural/unit_scale Float(0.01)
            binaural/head_radius Float(0.15)
            binaural/reflections/enabled Int(1)
            binaural/reflections/level Float(0.25)
            binaural/reflections/wall_cutoff Float(1000.0)
            binaural/reflections/room_width Float(4.0)
            binaural/reflections/room_depth Float(1.0)
            binaural/reflections/room_height Float(20.0)
            binaural/reverb/enabled Int(0)
            binaural/reverb/level Float(1.0)
            binaural/reverb/rt60 Float(0.5)
            binaural/reverb/size Float(2.0)
            binaural/reverb/rt60_low_ratio Float(1.5)
            binaural/reverb/rt60_high_ratio Float(0.75)
            binaural/diffuse_field_eq Int(1)
            binaural/sphere_coordinates Int(1)
            binaural/air_absorption Int(1)
            head/calibrate String("front")
            head/recenter Int(1)
            head/tracking/address String("/b/rotation")
            head/tracking/format String("quat")
            head/tracking/smoothing Float(0.999)
            head/tracking/invert Int(1)
            head/tracking/source String("nx")
            head/tracking/sony_port Int(5000)
        "#,
    );
}

#[test]
fn bridges() {
    gives(
        |s| {
            // An engine that has published no list takes the one path.
            bridges::set_render_bridge_paths(s, vec![" /b/a.so ".into(), "/b/b.so".into()]);
            bridges::resend_for_restart(s);
            s.inner.lock().unwrap().app.render_bridges = Some(RenderBridges::default());
            bridges::set_render_bridge_paths(s, vec!["/b/a.so".into(), " ".into()]);
            bridges::apply(s, bridges::Action::Add("/b/b.so".into()));
            bridges::apply(s, bridges::Action::Add("/b/b.so".into()));
            bridges::resend_for_restart(s);
            bridges::control_render_bridge_paths(s, &[]);
        },
        r#"
            render/bridge_path String("/b/a.so")
            render/bridge_path String("/b/a.so")
            render/bridge_paths String("/b/a.so")
            render/bridge_paths String("/b/a.so") String("/b/b.so")
            render/bridge_paths String("/b/a.so") String("/b/b.so")
            render/bridge_paths
        "#,
    );
}

#[test]
fn diag() {
    gives(
        |s| {
            diag::control_metering_rate_hz(s, 0.0);
            diag::control_diag_rate_hz(s, 5000.0);
            diag::control_diag_publication_enabled(s, 3);
            diag::control_diag_publication_enabled(s, 0);
            diag::subscribe_speaker_gaintable(s, -4, -1);
            diag::unsubscribe_speaker_gaintable(s);
        },
        r#"
            metering/rate_hz Float(1.0)
            diag/rate_hz Float(1000.0)
            diag/enabled Int(1)
            diag/enabled Int(0)
            debug/speaker_gaintable/subscribe Int(0) Int(-1)
            debug/speaker_gaintable/unsubscribe
        "#,
    );
}

#[test]
fn engine() {
    gives(
        |s| {
            engine::request_save_config(s);
            engine::control_reload_config(s);
            engine::control_restart(s);
            engine::control_log_level(s, " Debug ".into());
            engine::control_log_level(s, "other".into());
            engine::control_ramp_mode(s, "SAMPLE".into());
            engine::control_ramp_mode(s, "other".into());
            engine::set_object_generator(s, " Orbit ");
            engine::control_option(s, " Decode_Thread ".into(), json!(true));
            engine::control_option(s, "a".into(), json!(false));
            engine::control_option(s, "a".into(), json!(2));
            engine::control_option(s, "a".into(), json!(null));
            engine::control_option(s, " ".into(), json!(1));
            engine::apply_option_group(s, " live_input ");
            engine::apply_option_group(s, " ");
            engine::set_object_generator_param(s, " orbit ", " Speed ", json!(0.5));
            engine::set_object_generator_param(s, "orbit", "on", json!(true));
            engine::set_object_generator_param(s, "orbit", "on", json!([]));
            engine::set_object_generator_param(s, "", "on", json!(true));
            engine::set_phantom_extract_param(s, " Amount ", json!("Full"));
            engine::set_phantom_extract_param(s, " ", json!(1));
            engine::control_drc_mode(s, "line".into());
            engine::control_drc_weight(s, 2.0);
            engine::control_export_layout(s, Some(" room ".into()));
            engine::control_export_layout(s, Some(" ".into()));
            engine::control_export_layout(s, None);
        },
        r#"
            save_config
            reload_config
            restart
            log_level String("debug")
            ramp_mode String("sample")
            option String("object_generator_id") String("orbit")
            option String("decode_thread") Int(1)
            option String("a") Int(0)
            option String("a") Float(2.0)
            options/apply String("live_input")
            object_generator/param String("orbit") String("speed") Float(0.5)
            object_generator/param String("orbit") String("on") Bool(true)
            phantom_extract/param String("amount") String("Full")
            input/drc_mode String("line")
            input/drc_weight Float(1.0)
            layout/export String("room")
            layout/export
            layout/export
        "#,
    );
}

#[test]
fn engine_placement() {
    gives(
        |s| {
            let family = || Family::named("pcm");
            engine::set_placement_mode(s, family(), Some(PlacementMode::Room));
            engine::set_placement_mode(s, family(), None);
            engine::set_placement_layout(s, family(), json!({ "speakers": [] }));
            engine::preview_placement_layout(s, family(), json!({ "speakers": [] }));
            engine::clear_placement_layout(s, family());
        },
        r#"
            placement/mode String("pcm") String("room")
            placement/mode String("pcm") String("inherit")
            placement/layout String("pcm") String("{\"speakers\":[]}")
            placement/layout String("pcm") String("")
        "#,
    );
    // The entries before the mode; the entries themselves are the catalogue's.
    let (state, rx, issued) = guarding();
    engine::switch_placement_to_manual(&state, Family::named("pcm"));
    let sent = queued(&rx, issued);
    let [layout, mode] = sent.as_slice() else {
        panic!("{sent:?}");
    };
    let entries = r#"placement/layout String("pcm") String("{\"radius_m\":"#;
    assert!(layout.starts_with(entries), "{layout}");
    let manual = r#"placement/mode String("pcm") String("manual")"#;
    assert_eq!(mode, manual);
}

#[test]
fn engine_files() {
    gives(
        |s| engine_files::request_list(s, "filters"),
        r#"
            file/list String("filters")
        "#,
    );
}

#[test]
fn gain() {
    gives(
        |s| {
            gain::control_speaker_gain(s, 3, 9.0);
            gain::control_speaker_gain(s, -1, -1.0);
            gain::control_master_gain(s, 0.5);
            gain::control_object_mute(s, 12, 5);
            gain::control_object_mute(s, 12, 0);
            gain::control_speaker_mute(s, -2, 1);
            gain::control_speaker_mutes(s, &[(0, true), (1, false)]);
            gain::control_speaker_mutes(s, &[]);
            gain::control_loudness(s, 2);
            gain::control_auto_gain(s, 2);
            gain::control_auto_gain_ceiling(s, 3.0);
            gain::control_speaker_test_idle_feed(s, true);
            gain::control_speaker_test_idle_feed(s, false);
            gain::control_object_test_clip(s, " /a.wav ".into());
            gain::control_source_bounds(
                s,
                SourceBounds {
                    enabled: true,
                    min: [-2.0, 0.5, 0.0],
                    max: [1.0, -0.5, 0.25],
                },
            );
            gain::control_mute_static_objects(s, true, Some(1.0));
            gain::control_mute_static_objects(s, false, None);
            s.inner.lock().unwrap().app.producer_capabilities = None;
            gain::control_mute_static_objects(s, true, None);
        },
        r#"
            realtime/speaker_gain Int(3) Float(2.0) Int(1)
            realtime/speaker_gain Int(-1) Float(0.0) Int(2)
            realtime/master_gain Float(0.5) Int(3)
            object/12/mute Int(1)
            object/12/mute Int(0)
            config/speakers String("{\"speakerEdits\":[{\"id\":0,\"muted\":true}]}")
            config/speakers String("{\"speakerEdits\":[{\"id\":0,\"muted\":true},{\"id\":1,\"muted\":false}]}")
            loudness Int(1)
            auto_gain Int(1)
            auto_gain_ceiling Float(0.0)
            speaker_test/idle_feed Int(1)
            speaker_test/idle_feed Int(0)
            object_test/clip String(" /a.wav ")
            source_bounds Int(1) Float(-1.0) Float(1.0) Float(-0.5) Float(0.5) Float(0.0) Float(0.25)
            mute_static_objects Int(1) Float(40.0)
            mute_static_objects Int(0)
        "#,
    );
}

/// The test signals, sent with the model held (a lock taken again on the way
/// would never come back).
#[test]
fn test_signals() {
    fn object(s: &SharedState, ask: TestAsk) {
        let (isolation, signal) = ("test_only".into(), "pink".into());
        gain::control_object_test(s, ask, 2.0, -2.0, 0.5, 3.0, -1.0, isolation, signal);
    }
    fn orbit(s: &SharedState) {
        gain::control_object_test_rotation(s, "z".into(), 9.0, 0.0, 15.0, -10.0);
    }
    gives(
        |s| {
            gain::control_speaker_test(s, 4, 2.0, "test_only".into());
            gain::control_speaker_test(s, -1, 0.0, "test_only".into());
            speaker_test::start(s, 2, 0.0, "mix".into(), "burst");
            speaker_test::stop(s);
            speaker_test::stop(s);
            object(s, TestAsk::Start);
            object(s, TestAsk::Change);
            object(s, TestAsk::Stop);
            orbit(s);
        },
        r#"
            speaker_test Int(4) Float(1.0) String("test_only")
            speaker_test Int(-1) Float(0.0) String("test_only")
            speaker_test Int(2) Float(1.0) String("mix")
            speaker_test Int(-1) Float(0.0) String("mix")
            object_test Int(1) Float(1.0) Float(-1.0) Float(0.5) Float(1.0) Float(0.0) String("test_only") String("pink")
            object_test Int(1) Float(1.0) Float(-1.0) Float(0.5) Float(1.0) Float(0.0) String("test_only") String("pink")
            object_test Int(0) Float(1.0) Float(-1.0) Float(0.5) Float(1.0) Float(0.0) String("test_only") String("pink")
            object_test/rotation String("z") Float(4.0) Float(0.05) Float(15.0) Float(-10.0)
        "#,
    );

    // What waited for a renderer, and what one refused, is given again by the
    // service, for the renderer then shown: the orbit before the object.
    let (state, rx, _) = guarding();
    announce_nothing(&state);
    gain::control_speaker_test(&state, -1, 0.0, "test_only".into());
    object(&state, TestAsk::Stop);
    orbit(&state);
    test_stops::tick(&state, Instant::now());
    assert!(rx.next().is_none());
    let expected = [
        r#"speaker_test Int(-1) Float(0.0) String("test_only")"#,
        r#"object_test/rotation String("z") Float(4.0) Float(0.05) Float(15.0) Float(-10.0)"#,
        r#"object_test Int(0) Float(1.0) Float(-1.0) Float(0.5) Float(1.0) Float(0.0) String("test_only") String("pink")"#,
    ];
    for generation in [4, 5] {
        announce_guarding(&state, 7, generation);
        let issued = state.osc_tx.issued();
        test_stops::tick(&state, Instant::now());
        assert_eq!(queued(&rx, issued), expected, "{generation}");
        refuse_as_stale(&state);
    }
    // A start waits for nobody: it goes, stamped for no renderer.
    announce_nothing(&state);
    gain::control_speaker_test(&state, 4, 1.0, "test_only".into());
    let start = r#"speaker_test Int(4) Float(1.0) String("test_only")"#;
    assert_eq!(queued(&rx, Issued::Unknown), [start]);
}

#[test]
fn input() {
    gives(
        |s| {
            input::control_input_config_apply(s);
            input::set_input_mode(s, " Bridge ".into());
            input::control_input_mode(s, "live".into());
            input::control_input_mode(s, "other".into());
            input::set_live_input_node(s, " node ".into());
            input::set_live_input_description(s, " a sink ".into());
            input::set_carrier_channels(s, Some(200));
            input::set_carrier_channels(s, None);
            input::set_render_bridge_path(s, " /b/a.so ".into());
            input::set_orender_input_pipe(s, " /run/pipe ".into());
            input::apply_input(s);
            input::control_input_apply(s);
        },
        r#"
            config/input/apply
            input/mode String("pipe_bridge")
            input/mode String("pipewire")
            input/live/node String("node")
            input/live/description String("a sink")
            option String("live_input_carrier_channels") Int(64)
            option String("live_input_carrier_channels") Nil
            render/bridge_path String("/b/a.so")
            render/input_pipe String("/run/pipe")
            config/input/apply
            input/apply
        "#,
    );
}

#[test]
fn mpv_overlay() {
    gives(
        |s| {
            mpv_overlay::mpv_overlay_set_trail_prefs(s, true, 1500, "line".into(), 0.25);
            mpv_overlay::mpv_overlay_set_active(s, true);
            mpv_overlay::mpv_overlay_set_labels(s, false);
            mpv_overlay::mpv_overlay_set_objects(s, true);
            mpv_overlay::mpv_overlay_set_heatmap_enabled(s, false);
            mpv_overlay::mpv_overlay_set_heatmap_bands(s, 99);
            mpv_overlay::mpv_overlay_set_heatmap_colormap(s, -1);
            mpv_overlay::mpv_overlay_set_heatmap_custom_stops(s, vec![0.0, 0.5, 1.0]);
            mpv_overlay::mpv_overlay_set_heatmap_custom_stops(s, vec![]);
        },
        r#"
            overlay/trails Int(1) Int(1500) String("line") Float(0.25)
            overlay/enabled Int(1)
            overlay/labels Int(0)
            overlay/objects Int(1)
            overlay/heatmap_enabled Int(0)
            overlay/heatmap_bands Int(12)
            overlay/heatmap_colormap Int(0)
            overlay/heatmap_custom_stops Float(0.0) Float(0.5) Float(1.0)
            overlay/heatmap_custom_stops
        "#,
    );
}

/// Whichever renderer it is, `quit` is given to it.
#[test]
fn orender() {
    gives(
        orender::stop_orender,
        r#"
            quit
        "#,
    );
}

/// The second of two steps waits for the renderer's answer (tested in
/// `services::profile_steps`).
#[test]
fn profiles() {
    use profiles::{Action, NameEditor, apply};
    gives(
        |s| {
            {
                let mut live = s.inner.lock().unwrap();
                live.app.active_profile = Some("A".into());
                live.app.profile_names = vec!["A".into(), "B".into()];
            }
            let submit = |editor, name: &str| Action::Submit {
                editor,
                name: name.into(),
            };
            apply(s, Action::Switch("B".into()));
            apply(
                s,
                Action::SaveAndSwitch {
                    from: "A".into(),
                    to: "B".into(),
                },
            );
            apply(s, submit(NameEditor::Create, " C "));
            apply(s, submit(NameEditor::Rename("A".into()), "D"));
            apply(s, Action::Delete("A".into()));
            profiles::send_delete(s, &s.connection_request.lock().unwrap(), "A".into());
        },
        r#"
            profile/switch String("B")
            profile/switch String("B") String("save")
            profile/create String("C")
            profile/rename String("A") String("D")
            profile/switch String("B")
            profile/delete String("A")
        "#,
    );
}

#[test]
fn render() {
    gives(
        |s| {
            render::control_distance_model(s, " Linear ".into());
            render::control_distance_model(s, "other".into());
            render::control_distance_model_metric(s, " Chebyshev ".into());
            render::control_distance_model_metric(s, "other".into());
            render::control_distance_diffuse_metric(s, "spherical".into());
            render::control_distance_diffuse_mirror_axes(
                s,
                MirrorAxes {
                    x: true,
                    y: true,
                    z: false,
                },
            );
            render::control_distance_diffuse_enabled(s, 4);
            render::control_distance_diffuse_threshold(s, 0.0);
            render::control_distance_diffuse_curve(s, -1.0);
            render::control_hybrid_external_backend(s, " VBAP ".into());
            render::control_hybrid_external_backend(s, "hybrid".into());
            render::control_hybrid_internal_backend(s, "dbap".into());
            render::control_hybrid_metric(s, "Spherical".into());
            render::control_hybrid_metric(s, "other".into());
            render::control_hybrid_curve_smoothing(s, 2.0);
            render::set_hybrid_curve(s, vec![[0.0, -1.0], [0.5, 2.0]]);
            render::control_render_backend(s, " VBAP ".into());
            render::control_render_backend(s, " ".into());
        },
        r#"
            distance_model String("linear")
            distance_model_metric String("chebyshev")
            distance_diffuse/metric String("spherical")
            distance_diffuse/mirror_axes String("xy")
            distance_diffuse/enabled Int(1)
            distance_diffuse/threshold Float(0.01)
            distance_diffuse/curve Float(0.0)
            hybrid/external_backend String("vbap")
            hybrid/internal_backend String("dbap")
            hybrid/metric String("spherical")
            hybrid/curve_smoothing Float(1.0)
            hybrid/curve Float(0.0) Float(0.0) Float(0.5) Float(1.0)
            render_backend String("vbap")
        "#,
    );
}

#[test]
fn render_evaluation() {
    gives(
        |s| {
            render::control_render_evaluation_object_size_intervals(s, -1);
            render::control_render_evaluation_cartesian_x_size(s, 0);
            render::control_render_evaluation_cartesian_y_size(s, 21);
            render::control_render_evaluation_cartesian_z_size(s, 11);
            render::control_render_evaluation_cartesian_z_neg_size(s, -1);
            render::control_render_evaluation_mode(s, " Realtime ".into());
            render::control_render_evaluation_mode(s, "other".into());
            render::set_evaluation_grid_follows_bridge(s, true);
            render::set_evaluation_grid_follows_bridge(s, false);
            render::set_vbap_allow_negative_z(s, true);
            render::control_render_evaluation_polar_azimuth_resolution(s, 0);
            render::control_render_evaluation_polar_elevation_resolution(s, 90);
            render::control_render_evaluation_polar_distance_res(s, 8);
            render::control_render_evaluation_polar_distance_max(s, 0.0);
            render::control_render_evaluation_position_interpolation(s, 1);
            render::control_render_bridge_path(s, " /b/a.so ".into());
            render::control_render_input_pipe(s, " /run/pipe ".into());
        },
        r#"
            render_evaluation/object_size_intervals Int(0)
            render_evaluation/cartesian/x_size Int(1)
            render_evaluation/cartesian/y_size Int(21)
            render_evaluation/cartesian/z_size Int(11)
            render_evaluation/cartesian/z_neg_size Int(0)
            render_evaluation_mode String("realtime")
            option String("evaluation_grid") String("bridge")
            option String("evaluation_grid") String("custom")
            option String("vbap_allow_negative_z") Int(1)
            render_evaluation/polar/azimuth_resolution Int(1)
            render_evaluation/polar/elevation_resolution Int(90)
            render_evaluation/polar/distance_res Int(8)
            render_evaluation/polar/distance_max Float(0.01)
            render_evaluation/position_interpolation Int(1)
            render/bridge_path String("/b/a.so")
            render/input_pipe String("/run/pipe")
        "#,
    );
}

#[test]
fn render_backend_parameters_and_files() {
    gives(
        |s| {
            render::control_backend_param(s, "Spread".into(), json!(0.5), None);
            render::control_backend_param(s, "on".into(), json!(true), Some("vbap".into()));
            render::control_backend_param(s, "file".into(), json!("a.txt"), None);
            render::control_backend_param(s, "file".into(), json!(null), None);
            render::backend_file_list(s, "script".into());
        },
        r#"
            backend/param String("Spread") Float(0.5)
            backend/param String("vbap") String("on") Bool(true)
            backend/param String("file") String("a.txt")
            backend/file/list String("script")
        "#,
    );
    // Each names its request, numbered by the service.
    let (state, rx, issued) = guarding();
    let (backend, key) = (String::from("script"), String::from("file"));
    render::backend_file_get(&state, backend.clone(), key.clone(), None);
    render::backend_file_get(&state, backend.clone(), key.clone(), Some("a.txt".into()));
    render::backend_file_put(&state, backend, key, "a.txt".into(), "text".into());
    let sent = queued(&rx, issued);
    let expected = [
        r#"backend/file/get String("script") String("file") String("") String(""#,
        r#"backend/file/get String("script") String("file") String("a.txt") String(""#,
        r#"backend/file/put String("script") String("file") String("a.txt") String("text") String(""#,
    ];
    assert_eq!(sent.len(), expected.len());
    for (sent, expected) in sent.iter().zip(expected) {
        let request = sent
            .strip_prefix(expected)
            .unwrap_or_else(|| panic!("{sent}"));
        assert!(request.ends_with("\")") && !request.contains(' '), "{sent}");
    }
}

#[test]
fn resampling() {
    use resampling::SyncSetting;
    gives(
        |s| {
            resampling::set_source_clock(s, "follow");
            resampling::set_source_clock(s, "other");
            resampling::set_sync_setting(s, SyncSetting::LoopBandwidthHz, 0.5);
            resampling::set_sync_setting(s, SyncSetting::RealignThresholdMs, 0.0);
            resampling::set_sync_setting(s, SyncSetting::RealignThresholdMs, f64::NAN);
            resampling::set_latency_target(s, 80);
            resampling::control_latency_target(s, 0);
        },
        r#"
            option String("source_clock") String("follow")
            option String("loop_bandwidth_hz") Float(0.5)
            option String("realign_threshold_ms") Float(1.0)
            latency_target Int(80)
            latency_target Int(1)
        "#,
    );
}

#[test]
fn speakers() {
    gives(
        |s| {
            let room = RoomRatio {
                width: 1.0,
                length: 2.0,
                height: 0.5,
                rear: 0.75,
                lower: 0.25,
                center_blend: 2.0,
                scale_m: 3.5,
                ..Default::default()
            };
            speakers::preview_room_geometry(s, room.clone());
            speakers::control_room_geometry(s, room);
            speakers::control_room_ratio(s, 0.0, 0.0, 0.0);
            speakers::control_layout_config(s, json!({ "a": [1] }));
            speakers::control_layout_config_apply(s);
            speakers::apply_layout_document(s, json!({}));
            speakers::control_speakers_config(s, json!({ "b": null }));
            speakers::control_speaker_az(s, -1, 30.0);
            speakers::control_speaker_el(s, 1, 15.0);
            speakers::control_speaker_distance(s, 1, 0.0);
            speakers::control_speaker_x(s, 1, 2.0);
            speakers::control_speaker_y(s, 1, -2.0);
            speakers::control_speaker_z(s, 1, 0.5);
            speakers::control_speaker_coord_mode(s, 1, " Cartesian ".into());
            speakers::control_speaker_coord_mode(s, 1, "other".into());
            speakers::control_speaker_delay(s, 1, -1.0);
            speakers::control_speaker_correction_filter(s, 1, Some(" /f.wav ".into()), None);
            speakers::clear_speaker_correction_filter(s, 1, None);
            let shown = crate::model::app_state::MeasuredFilterId {
                hash: "0123456789abcdef".into(),
                source_rate: 44_100,
            };
            let file = Some("/f.wav".into());
            speakers::control_speaker_correction_filter(s, 1, file, Some(shown.clone()));
            speakers::clear_speaker_correction_filter(s, 1, Some(shown));
            speakers::control_speaker_spatialize(s, 1, 0);
            speakers::control_speaker_name(s, 1, " Ls ".into());
            speakers::control_speaker_name(s, 1, " ".into());
            speakers::control_speaker_freq_low(s, 1, 80.0);
            speakers::control_speaker_freq_low(s, 1, 0.0);
            speakers::control_speaker_freq_high(s, 1, 120.0);
            speakers::control_speakers_apply(s);
            speakers::control_speakers_add(s, " ".into(), 1.0, 2.0, 0.0, 1, -1.0);
            speakers::control_speakers_remove(s, -1);
            speakers::control_speakers_move(s, 2, -1);
        },
        r#"
            config/layout String("{\"radiusM\":3.5}")
            room_ratio_center_blend Float(1.0)
            room_ratio Float(1.0) Float(2.0) Float(0.5)
            room_ratio_rear Float(0.75)
            room_ratio_lower Float(0.25)
            room_ratio Float(0.01) Float(0.01) Float(0.01)
            config/layout String("{\"a\":[1]}")
            config/layout/apply
            config/layout String("{}")
            config/layout/apply
            config/speakers String("{\"b\":null}")
            config/layout String("{\"speakerEdits\":[{\"azimuth\":30.0,\"id\":0}]}")
            config/layout String("{\"speakerEdits\":[{\"elevation\":15.0,\"id\":1}]}")
            config/layout String("{\"speakerEdits\":[{\"distance\":0.009999999776482582,\"id\":1}]}")
            config/layout String("{\"speakerEdits\":[{\"id\":1,\"x\":1.0}]}")
            config/layout String("{\"speakerEdits\":[{\"id\":1,\"y\":-1.0}]}")
            config/layout String("{\"speakerEdits\":[{\"id\":1,\"z\":0.5}]}")
            config/layout String("{\"speakerEdits\":[{\"coordMode\":\"cartesian\",\"id\":1}]}")
            config/layout String("{\"speakerEdits\":[{\"coordMode\":\"polar\",\"id\":1}]}")
            config/speakers String("{\"speakerEdits\":[{\"delayMs\":0.0,\"id\":1}]}")
            config/speakers String("{\"speakerEdits\":[{\"correctionFilter\":\"/f.wav\",\"id\":1,\"replacesMeasured\":null}]}")
            config/speakers String("{\"speakerEdits\":[{\"correctionFilter\":null,\"id\":1,\"replacesMeasured\":null}]}")
            config/speakers String("{\"speakerEdits\":[{\"correctionFilter\":\"/f.wav\",\"id\":1,\"replacesMeasured\":{\"hash\":\"0123456789abcdef\",\"sourceRate\":44100}}]}")
            config/speakers String("{\"speakerEdits\":[{\"correctionFilter\":null,\"id\":1,\"replacesMeasured\":{\"hash\":\"0123456789abcdef\",\"sourceRate\":44100}}]}")
            config/layout String("{\"speakerEdits\":[{\"id\":1,\"spatialize\":false}]}")
            config/layout String("{\"speakerEdits\":[{\"id\":1,\"name\":\"Ls\"}]}")
            config/layout String("{\"speakerEdits\":[{\"freqLow\":80.0,\"id\":1}]}")
            config/layout String("{\"speakerEdits\":[{\"freqLow\":null,\"id\":1}]}")
            config/layout String("{\"speakerEdits\":[{\"freqHigh\":120.0,\"id\":1}]}")
            config/layout/apply
            config/layout String("{\"addSpeaker\":{\"azimuth\":1.0,\"delayMs\":0.0,\"distance\":0.009999999776482582,\"elevation\":2.0,\"name\":\"speaker\",\"spatialize\":true}}")
            config/layout/apply
            config/layout String("{\"removeSpeaker\":0}")
            config/layout/apply
            config/layout String("{\"moveSpeaker\":{\"from\":2,\"to\":0}}")
            config/layout/apply
        "#,
    );
}

/// Run `upload` with this thread as the listener, on datagrams, until it is
/// done: what it queued, `seen` called for each before it counts as sent.
fn uploaded<R: Send>(
    (state, rx, issued): &(SharedState, Outbox, Issued),
    upload: impl FnOnce() -> R + Send,
    mut seen: impl FnMut(&[OscType]),
) -> (R, Vec<String>) {
    std::thread::scope(|scope| {
        let uploader = scope.spawn(upload);
        let mut sent = Vec::new();
        loop {
            let done = uploader.is_finished();
            while let Some(queued) = rx.next() {
                sent.push(line(&queued.control));
                assert_eq!(queued.issued, *issued);
                if let Control::SendUpload {
                    transfer,
                    bytes,
                    args,
                    ..
                } = queued.control
                {
                    seen(&args);
                    state.stats.send_window.release(bytes);
                    state.stats.upload_link.handled(transfer, true, false);
                }
            }
            if done {
                return (uploader.join().unwrap(), sent);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    })
}

/// To an engine without stores.
#[test]
fn sofa() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.sofa");
    std::fs::write(&file, [1, 2, 3]).unwrap();
    let (state, rx) = state_with_outbox(Arc::new(|| {}));
    let ticket = engine_files::upload_ticket(&state, Setting::Hrir);
    let bench = (state, rx, Issued::Plain);
    let upload = || sofa::upload_to_renderer(&bench.0, dir.path(), &file, ticket);
    let (result, sent) = uploaded(&bench, upload, |_| {});
    assert_eq!(result, Ok(1));
    assert_eq!(
        sent,
        [
            r#"[first true, 0 bytes] binaural/hrtf_upload/begin String("a.sofa") Int(3)"#,
            "[first false, 3 bytes] binaural/hrtf_upload/chunk Int(0) Blob([1, 2, 3])",
            "[first false, 0 bytes] binaural/hrtf_upload/end Int(1)",
        ]
    );
}

/// A file that grew since its `begin`: the `end` names a count the engine
/// cannot accept.
#[test]
fn engine_files_upload_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.wav");
    std::fs::write(&file, [1, 2, 3]).unwrap();
    let bench = guarding();
    let ticket = engine_files::upload_ticket(&bench.0, Setting::ObjectClip);
    let upload = || engine_files::upload(&bench.0, "clips", &file, ticket);
    let (result, sent) = uploaded(&bench, upload, |args| {
        if args.len() == 4 {
            std::fs::write(&file, [1, 2, 3, 4]).unwrap();
        }
    });
    result.unwrap_err();
    assert_eq!(
        sent[1..],
        [
            "[first false, 3 bytes] file/upload/chunk Int(0) Blob([1, 2, 3])",
            "[first false, 0 bytes] file/upload/end Int(-1)",
        ]
    );
}

/// Into one of an engine's stores.
#[test]
fn engine_files_upload() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.wav");
    std::fs::write(&file, [1, 2, 3]).unwrap();
    let bench = guarding();
    let state = &bench.0;
    state.stats.registered.store(true, Ordering::Relaxed);
    let ticket = engine_files::upload_ticket(state, Setting::CorrectionFilter(0));
    let upload = || engine_files::upload(state, "filters", &file, ticket);
    let mut id = String::new();
    let mut handled = 0;
    let name = engine_files::store_name(&file).unwrap();
    let (result, sent) = uploaded(&bench, upload, |args| {
        handled += 1;
        if let [_, _, _, OscType::String(given)] = args {
            id.clone_from(given);
        }
        if handled == 3 {
            // The engine's answer to the `end`.
            crate::osc::dispatch::apply_event(
                &mut state.inner.lock().unwrap(),
                crate::osc::parser::OscEvent::StateFileUpload {
                    store: "filters".into(),
                    name: name.clone(),
                    status: "stored".into(),
                    message: String::new(),
                    id: id.clone(),
                },
            );
        }
    });
    assert_eq!(result, Ok((name.clone(), 1)));
    let begin = format!(
        r#"[first true, 0 bytes] file/upload/begin String("filters") String("{name}") Int(3) String("{id}")"#
    );
    assert_eq!(
        sent,
        [
            begin.as_str(),
            "[first false, 3 bytes] file/upload/chunk Int(0) Blob([1, 2, 3])",
            "[first false, 0 bytes] file/upload/end Int(1)",
        ]
    );
}
