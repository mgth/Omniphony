//! The other half of the Studio widget check: the steps and the defaults the
//! Studio spells as literals, held to the published schema as
//! [`studio_widget_ranges_follow_the_schema`](super) holds the ranges.
//!
//! - **Steps**: every row of [`UI_ROWS`] whose range is checked has its step
//!   checked too, read beside that range, so a new row joins by itself. A
//!   slider's step is the grid its value snaps to; a drag field's is its
//!   `speed`, the value one point of drag adds. An integer option publishes
//!   no step: a slider over one must step by 1, and a drag field's speed is
//!   not compared.
//! - **Defaults**: the value a widget shows before the renderer has published
//!   one, and the one a double click puts back. They are spelled in too many
//!   ways to be derived from the widget, so [`DEFAULTS`] quotes them. The test
//!   asks that every option the Studio UI writes, those of the [`DOCUMENTS`]
//!   it sends whole included, be quoted there or excused in [`NOT_HELD`], and
//!   finds by itself the fallbacks read through the panels'
//!   generic readers (`number`, `flag`, `text`, `option_f64`, `option_bool`,
//!   `option_str`). It does not see a second fallback on a typed mirror
//!   (`live.app.x.unwrap_or(…)`) of an option already quoted, nor one applied
//!   to a generic reader's result further on, through a variable.
//!
//! What differs today is listed in [`KNOWN_STEP_DRIFT`] and
//! [`KNOWN_DEFAULT_DRIFT`], both sides, and counted by the ratchet: which side
//! is right is a behaviour decision, not this test's.

use super::*;

/// `(file, key, the Studio's, the schema's)`, in the option's unit, as
/// [`shown`] prints them. Once per place that spells it, so that correcting
/// one of two copies shows.
type Drift = (&'static str, &'static str, &'static str, &'static str);

/// Steps that differ from the schema's.
pub(super) const KNOWN_STEP_DRIFT: &[Drift] = &[
    // Ten times coarser than the schema: 0.01 cannot be set.
    ("panels/binaural.rs", "binaural_unit_scale_m", "0.1", "0.01"),
    // Half a kilohertz, against 100 Hz.
    (
        "panels/binaural.rs",
        "reflections_wall_cutoff_hz",
        "500",
        "100",
    ),
    ("panels/binaural.rs", "reverb_rt60_s", "0.05", "0.01"),
    // A drag field's speed, finer than the schema's step: any value can be
    // typed.
    ("panels/renderer.rs", "vbap_distance_max", "0.01", "0.1"),
];

/// Defaults that differ from the schema's. A `null` there is either an option
/// the renderer publishes the value of once built (the grids, the negative-Z
/// switch), the Studio's being a stand-in until then, or one that is unset by
/// default (`latency_target`), where the Studio's stays on show.
pub(super) const KNOWN_DEFAULT_DRIFT: &[Drift] = &[
    // The engine declares `exact`; the panel shows this one
    // while it has neither the option nor its schema.
    (
        "src/panels/binaural.rs",
        "hrir_update_lattice",
        "\"balanced\"",
        "\"exact\"",
    ),
    ("src/panels/latency.rs", "latency_target", "500", "null"),
    // Standard output, which the schema leaves unset.
    ("src/panels/audio_output.rs", "output_file", "\"-\"", "\"\""),
    // The first format of the list, for a renderer left to its own.
    (
        "src/panels/audio_output.rs",
        "output_file_format",
        "\"raw_f32\"",
        "\"\"",
    ),
    // The model's room before the first snapshot, spelled in two places.
    ("core/src/model/app_state.rs", "room_ratio_rear", "1", "2"),
    ("core/src/model/app_state.rs", "room_ratio_rear", "1", "2"),
    (
        "src/panels/renderer.rs",
        "vbap_allow_negative_z",
        "false",
        "null",
    ),
    // A grid field shows its floor until the renderer publishes a value.
    (
        "src/panels/renderer.rs",
        "evaluation_cartesian_x_size",
        "1",
        "null",
    ),
    (
        "src/panels/renderer.rs",
        "evaluation_cartesian_y_size",
        "1",
        "null",
    ),
    (
        "src/panels/renderer.rs",
        "evaluation_cartesian_z_size",
        "1",
        "null",
    ),
    (
        "src/panels/renderer.rs",
        "evaluation_cartesian_z_neg_size",
        "0",
        "null",
    ),
    (
        "src/panels/renderer.rs",
        "vbap_azimuth_resolution",
        "1",
        "360",
    ),
    (
        "src/panels/renderer.rs",
        "vbap_elevation_resolution",
        "1",
        "null",
    ),
    ("src/panels/renderer.rs", "vbap_distance_res", "1", "8"),
];

/// Rows whose range is checked and whose step cannot be, each for a reason.
pub(super) const UNCHECKED_STEPS: &[(&str, &str, &str)] = &[
    (
        "panels/binaural.rs",
        "reverb_rt60_low_ratio",
        "a constant step in octaves is not one in the ratio",
    ),
    (
        "panels/binaural.rs",
        "reverb_rt60_high_ratio",
        "a constant step in octaves is not one in the ratio",
    ),
];

/// The steps of the [`Bounds::Pair`] rows, `(key, file, text)`: the text, found
/// once in the file under `omniphony-studio-egui/`, holds the step at `{}`.
const PAIR_STEPS: &[(&str, &str, &str)] = &[
    (
        "loop_bandwidth_hz",
        "src/panels/latency.rs",
        r#"(SyncSetting::LoopBandwidthHz, "sync.loopBandwidth", "help.sync.loopBandwidth", {},"#,
    ),
    (
        "realign_threshold_ms",
        "src/panels/latency.rs",
        r#"(SyncSetting::RealignThresholdMs, "sync.realignThreshold", "help.sync.realignThreshold", {},"#,
    ),
];
/// How the pairs' widget gets that step from the table.
const PAIR_STEP_FROM: &str = "for (index, (setting, label, help, speed, decimals, suffix)) in \
     ROWS.into_iter().enumerate()";
/// The range of the pairs' widget.
const PAIR_RANGE: &str = ".range(min..=max)";

/// The functions of `src/ui/widgets.rs` a checked slider goes through, each with
/// the text that hands its `step` on, the only place it names it: the literal a
/// panel passes is then the grid its slider has.
const FORWARDS: &[(&str, &str)] = &[
    (
        "stepped",
        "{ slider.step_by(step).clamping(egui::SliderClamping::Edits) }",
    ),
    (
        "slider_row",
        "let slider = egui::Slider::new(value, range).logarithmic(logarithmic); \
         let response = stepped(slider, step).show_value(false).ui(ui); \
         name_control(&response, label); response.changed()",
    ),
    (
        "value_slider",
        "{ slider_row(ui, label, None, value, range, step, format, None, false) }",
    ),
    (
        "value_slider_help",
        "{ value_slider_help_inactive(ui, label, help, value, range, step, format, None) }",
    ),
    (
        "value_slider_help_inactive",
        "slider_row(ui, label, Some(Trigger::Card(help)), value, range, step, format, inactive, \
         false)",
    ),
    (
        "log_slider_help",
        "slider_row(ui, label, Some(Trigger::Card(help)), value, range, step, format, None, true)",
    ),
];

/// Where the Studio spells an option's default.
struct Spelled {
    /// Path under `omniphony-studio-egui/`.
    file: &'static str,
    /// The option of each `{}`, in order; `key[i]` is one number of an array.
    keys: &'static [&'static str],
    /// The text around the literals, found once in the file, as [`compact`]
    /// reads both: a reformatted line stays the same text.
    text: &'static str,
}

const fn at(file: &'static str, keys: &'static [&'static str], text: &'static str) -> Spelled {
    Spelled { file, keys, text }
}

const AUDIO: &str = "src/panels/audio.rs";
const BINAURAL: &str = "src/panels/binaural.rs";
/// The Studio's model, and the ratios of its room in the order it spells them.
const MODEL: &str = "core/src/model/app_state.rs";
const ROOM: &[&str] = &[
    "room_ratio[0]",
    "room_ratio[1]",
    "room_ratio[2]",
    "room_ratio_rear",
    "room_ratio_lower",
    "room_ratio_center_blend",
];
/// The functions that give the model its first values, `new` over `default`: a
/// `Some(…)` there is shown in place of the panel's own fallback, so each is
/// quoted in [`DEFAULTS`] or listed in [`MODEL_STATE`].
const MODEL_STARTS: &[&str] = &[
    "pub fn new(layouts: Vec<Layout>) -> Self {",
    "impl Default for AppState { fn default() -> Self {",
];
/// The model's first values that are no option's.
const MODEL_STATE: &[&str] = &[
    // What the renderer runs, not what is asked of it.
    "input_active_mode: Some(",
    "input_apply_pending: Some(",
    // The Studio's own metering setting, and the log level: neither is in the
    // registry.
    "osc_metering_enabled: Some(",
    "log_level: Some(",
];
const DRC: &str = "src/panels/drc.rs";
const HYBRID: &str = "src/panels/hybrid.rs";
const RENDERER: &str = "src/panels/renderer.rs";
const SOURCES: &str = "src/panels/sources_2d.rs";

const DEFAULTS: &[Spelled] = &[
    // The live model at startup and on a reset, then the two it is made from.
    at(
        MODEL,
        ROOM,
        "layouts, selected_layout_key: None, room_ratio: RoomRatio { width: {}, length: {}, \
         height: {}, rear: {}, lower: {}, center_blend: {}, scale_m",
    ),
    at(
        MODEL,
        ROOM,
        "impl Default for RoomRatio { fn default() -> Self { Self { width: {}, length: {}, \
         height: {}, rear: {}, lower: {}, center_blend: {}, scale_m",
    ),
    at(
        MODEL,
        &["ramp_mode"],
        "audio: RuntimeAudioState { ramp_mode: Some({}.to_string()), ..",
    ),
    at(
        MODEL,
        &["input_mode"],
        "live_options: LiveOptionsState::default(), input_mode: Some({}.to_string()),",
    ),
    at(MODEL, &["drc_weight"], "drc_weight: Some({}),"),
    at(
        MODEL,
        &["evaluation_object_size_intervals"],
        "object_size_intervals: {}, binaural: None",
    ),
    at(
        "src/panels/audio_output.rs",
        &["output_file_format"],
        "FILE_FORMATS.iter().any(|(id, _)| id == f)).unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        "core/src/host/commands/resampling.rs",
        &["source_clock"],
        "pub const SOURCE_CLOCKS: [&str; 4] = [{}, ",
    ),
    // Where the published document says neither on nor off.
    at(
        BINAURAL,
        &["brir_head_tracking"],
        "Some(serde_json::Value::Bool(false)) => \"off\", _ => {}, }",
    ),
    at(
        BINAURAL,
        &["head_tracking_osc_address"],
        r#"text(doc, &["tracking", "address"]).{};"#,
    ),
    at(
        SOURCES,
        &["object_generator_id"],
        r#"option_str("object_generator_id").{}, "#,
    ),
    // The section's summary line.
    at(
        RENDERER,
        &["render_evaluation_mode"],
        "live.app.render_evaluation_mode_state.selection.clone()).unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        RENDERER,
        &["render_backend"],
        ".or_else(|| b.selection.clone()).unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        AUDIO,
        &["master_gain"],
        "let mut value = gain.unwrap_or({})",
    ),
    // A double click on the slider.
    at(
        AUDIO,
        &["master_gain", "master_gain"],
        "if response.double_clicked() { value = {}; self.set_master_gain({});",
    ),
    at(AUDIO, &["auto_gain"], "live.app.auto_gain.unwrap_or({})"),
    at(
        AUDIO,
        &["auto_gain_ceiling_db"],
        "live.app.auto_gain_ceiling_db.unwrap_or({})",
    ),
    at(
        "src/panels/audio_input.rs",
        &["input_mode"],
        "live.app.input_mode.clone().unwrap_or_else(|| {}.to_owned())",
    ),
    // The two fields' placeholders, the renderer's own names, are not held: the
    // schema publishes an empty default.
    at(
        "src/panels/audio_input.rs",
        &["live_input_node"],
        "live.app.live_input.node.clone().{},",
    ),
    at(
        "src/panels/audio_input.rs",
        &["live_input_description"],
        "live.app.live_input.description.clone().{},",
    ),
    at(
        "src/panels/audio_output.rs",
        &["output_file"],
        "let file = audio.audio_output_file.clone().unwrap_or_else(|| {}.into());",
    ),
    // The row, then the section's summary.
    at(
        "src/panels/audio_output.rs",
        &["output_device"],
        "let current = audio.audio_output_device.clone().{};",
    ),
    at(
        "src/panels/audio_output.rs",
        &["output_device"],
        ".or_else(|| audio.audio_output_device.clone()).{};",
    ),
    // The rate shown, then the one that text which is no number asks for.
    at(
        "src/panels/audio_output.rs",
        &["output_sample_rate"],
        "self.sample_rate_row(ui, audio.audio_sample_rate.unwrap_or({}));",
    ),
    at(
        "src/panels/audio_output.rs",
        &["output_sample_rate"],
        "apply = Some(text.trim().parse::<u32>().unwrap_or({}));",
    ),
    at(
        "src/panels/audio_output.rs",
        &["output_channel_mapping"],
        r#"option_str("output_channel_mapping").unwrap_or_else(|| {}.to_owned())"#,
    ),
    at(
        BINAURAL,
        &["hrir_source"],
        r#"text(doc, &["hrirSource"]).unwrap_or_else(|| {}.to_owned())"#,
    ),
    at(
        BINAURAL,
        &["binaural_diffuse_field_eq"],
        r#"flag(doc, &["diffuseFieldEq"], {})"#,
    ),
    at(
        BINAURAL,
        &["binaural_head_radius_m"],
        r#"number(doc, &["headRadiusM"], {})"#,
    ),
    at(
        BINAURAL,
        &["hrir_update_lattice"],
        r#"option_str("hrir_update_lattice").unwrap_or_else(|| {}.to_owned())"#,
    ),
    at(
        BINAURAL,
        &["brir_max_length_s"],
        r#"number(doc, &["brir", "maxLengthS"], {})"#,
    ),
    at(
        BINAURAL,
        &["brir_tail_floor_db"],
        r#"number(doc, &["brir", "tailFloorDb"], {})"#,
    ),
    at(
        BINAURAL,
        &["brir_room_level_db"],
        r#"option_f64("brir_room_level_db")
            .unwrap_or_else(|| number(doc, &["brir", "roomLevelDb"], {}))"#,
    ),
    at(
        BINAURAL,
        &["binaural_sphere_coordinates"],
        r#"flag(doc, &["sphereCoordinates"], {})"#,
    ),
    at(
        BINAURAL,
        &["binaural_unit_scale_m"],
        r#"number(doc, &["unitScaleM"], {})"#,
    ),
    at(
        BINAURAL,
        &["binaural_air_absorption"],
        r#"flag(doc, &["airAbsorption"], {})"#,
    ),
    at(
        BINAURAL,
        &["reflections_enabled"],
        r#"flag(doc, &["reflections", "enabled"], {})"#,
    ),
    at(
        BINAURAL,
        &["reflections_level"],
        r#"number(doc, &["reflections", "level"], {})"#,
    ),
    // An axis missing from the published room, then the whole room missing.
    at(
        BINAURAL,
        &[
            "reflections_room_width_m",
            "reflections_room_depth_m",
            "reflections_room_height_m",
        ],
        "[get(0, {}), get(1, {}), get(2, {})]",
    ),
    at(
        BINAURAL,
        &[
            "reflections_room_width_m",
            "reflections_room_depth_m",
            "reflections_room_height_m",
        ],
        ".unwrap_or([{}, {}, {}])",
    ),
    at(
        BINAURAL,
        &["reflections_wall_cutoff_hz"],
        r#"number(doc, &["reflections", "wallCutoffHz"], {})"#,
    ),
    at(
        BINAURAL,
        &["reverb_enabled"],
        r#"flag(doc, &["reverb", "enabled"], {})"#,
    ),
    at(
        BINAURAL,
        &["reverb_level"],
        r#"number(doc, &["reverb", "level"], {})"#,
    ),
    at(
        BINAURAL,
        &["reverb_rt60_s"],
        r#"number(doc, &["reverb", "rt60S"], {})"#,
    ),
    at(
        BINAURAL,
        &["reverb_size"],
        r#"number(doc, &["reverb", "size"], {})"#,
    ),
    at(
        BINAURAL,
        &["reverb_rt60_low_ratio"],
        r#"number(doc, &["reverb", "rt60LowRatio"], {})"#,
    ),
    at(
        BINAURAL,
        &["reverb_rt60_high_ratio"],
        r#"number(doc, &["reverb", "rt60HighRatio"], {})"#,
    ),
    at(
        BINAURAL,
        &["binaural_lfe_gain_db"],
        "live.option_f64(KEY).unwrap_or({}) as f32 }; \
         let changed = Group::new(t(\"binaural.lfeTitle\"))",
    ),
    at(
        BINAURAL,
        &["head_tracking_smoothing"],
        r#"number(doc, &["tracking", "smoothing"], {})"#,
    ),
    at(
        BINAURAL,
        &["head_tracking_invert"],
        r#"flag(doc, &["tracking", "invert"], {})"#,
    ),
    at(
        BINAURAL,
        &["head_tracking_format"],
        r#"text(doc, &["tracking", "format"]).unwrap_or_else(|| {}.to_owned())"#,
    ),
    at(
        "core/src/model/binaural.rs",
        &["head_tracking_sony_port"],
        "pub const DEFAULT_SONY_PORT: u16 = {};",
    ),
    at(
        DRC,
        &["dialogue_gain_db"],
        r#"option_f64("dialogue_gain_db").unwrap_or({})"#,
    ),
    at(
        DRC,
        &["drc_mode"],
        "live.app.drc_mode.clone().unwrap_or_else(|| {}.to_owned())",
    ),
    at(DRC, &["drc_weight"], "live.app.drc_weight.unwrap_or({})"),
    at(
        DRC,
        &["use_loudness"],
        "live.app.loudness.unwrap_or({}) != 0",
    ),
    at(
        HYBRID,
        &["hybrid_external_backend"],
        "hybrid.external_backend.clone().unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        HYBRID,
        &["hybrid_internal_backend"],
        "hybrid.internal_backend.clone().unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        HYBRID,
        &["hybrid_metric"],
        "hybrid.metric.clone().unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        HYBRID,
        &["hybrid_curve_smoothing"],
        "let mut smoothing = hybrid.curve_smoothing.unwrap_or({})",
    ),
    // The curve's preview.
    at(
        HYBRID,
        &["hybrid_curve_smoothing"],
        "points.clone(), hybrid.curve_smoothing.unwrap_or({})",
    ),
    at(
        "core/src/host/commands/resampling.rs",
        &["loop_bandwidth_hz", "realign_threshold_ms"],
        "pub fn default(self) -> f64 { match self { \
         Self::LoopBandwidthHz => {}, Self::RealignThresholdMs => {}, } }",
    ),
    at(
        "src/panels/latency.rs",
        &["latency_target"],
        "target.unwrap_or({}).max(1)",
    ),
    at(
        "src/panels/room.rs",
        &["room_ratio_center_blend"],
        "if slider.double_clicked() || value.double_clicked() { *blend = {};",
    ),
    at(
        "src/panels/speaker_editor.rs",
        &["output_correction"],
        r#"option_bool("output_correction").unwrap_or({})"#,
    ),
    at(
        SOURCES,
        &["surround_placement"],
        r#"option_str("surround_placement").unwrap_or_else(|| {}.to_owned())"#,
    ),
    at(
        SOURCES,
        &["synthetic_objects_enabled"],
        r#"option_bool("synthetic_objects_enabled").unwrap_or({})"#,
    ),
    at(
        SOURCES,
        &["phantom_extract_mode"],
        r#"option_str("phantom_extract_mode").unwrap_or_else(|| {}.to_owned())"#,
    ),
    at(
        RENDERER,
        &["decode_thread"],
        r#"option_bool("decode_thread").unwrap_or({})"#,
    ),
    at(
        RENDERER,
        &["render_backend"],
        "b.selection.clone().unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        RENDERER,
        &["render_evaluation_mode"],
        "s.selection.clone().unwrap_or_else(|| {}.to_owned())",
    ),
    at(
        RENDERER,
        &["render_evaluation_position_interpolation"],
        "live.app.vbap_polar.position_interpolation.unwrap_or({})",
    ),
    at(
        RENDERER,
        &["vbap_allow_negative_z"],
        "let mut below = allow_neg_z.unwrap_or({})",
    ),
    at(
        RENDERER,
        &["vbap_distance_max"],
        "polar.distance_max.unwrap_or({})",
    ),
    at(
        RENDERER,
        &["vbap_distance_model"],
        ".distance_model.value.clone().unwrap_or_else(|| {}.into())",
    ),
    at(
        RENDERER,
        &["distance_model_metric"],
        ".distance_model.metric.clone().unwrap_or_else(|| {}.into())",
    ),
    at(
        RENDERER,
        &["distance_diffuse"],
        "let enabled = state.enabled.unwrap_or({})",
    ),
    at(
        RENDERER,
        &["distance_diffuse_metric"],
        "state.metric.clone().unwrap_or_else(|| {}.into())",
    ),
    at(
        RENDERER,
        &["distance_diffuse_threshold"],
        "state.threshold.unwrap_or({})",
    ),
    at(
        RENDERER,
        &["distance_diffuse_curve"],
        "state.curve.unwrap_or({})",
    ),
    at(
        RENDERER,
        &["ramp_mode"],
        ".ramp_mode.clone().unwrap_or_else(|| {}.into())",
    ),
    at(
        RENDERER,
        &["sample_ramp_stride"],
        r#"option_f64("sample_ramp_stride").unwrap_or({})"#,
    ),
    at(
        RENDERER,
        &["crossover_type"],
        r#"option_str("crossover_type").unwrap_or_else(|| {}.into())"#,
    ),
    at(
        RENDERER,
        &["crossover_fir_transition_ratio"],
        r#"option_f64("crossover_fir_transition_ratio").unwrap_or({})"#,
    ),
];

/// Options the Studio UI writes whose default [`DEFAULTS`] does not quote, each
/// for a reason. A [`Bounds::Grid`] row needs none: its floor is read.
const NOT_HELD: &[(&str, &str)] = &[
    (
        "binaural_mode",
        "one choice with `output_mode`, resolved by `OutputMode::from_state`",
    ),
    (
        "output_mode",
        "one choice with `binaural_mode`, resolved by `OutputMode::from_state`",
    ),
    (
        "head_tracking_source",
        "an enum variant, `TrackingSource::from_state`",
    ),
    (
        "distance_diffuse_mirror_axes",
        "three switches, `MirrorAxes::default`, over one name",
    ),
    (
        "evaluation_grid",
        "a switch over the enum's two names; no value reads as `custom`, no literal says so",
    ),
    (
        "live_input_carrier_channels",
        "unset is the switch off; the number switching it on asks for is no default",
    ),
    (
        "output_backend",
        "a choice between a file and the rest; no value is the rest",
    ),
];

/// The literal by which the Studio says an optional option is unset, and the
/// text that makes it so in its model.
const UNSET: &[(&str, f64, &str, &str)] = &[(
    "output_sample_rate",
    0.0,
    "core/src/host/commands/audio.rs",
    "audio_sample_rate = (rate > 0).then_some(rate);",
)];

/// A document the Studio sends whole, whose fields the host turns into option
/// writes. The scan of the commands follows addresses and keys, and a document
/// names neither: its fields are listed here.
struct Document {
    /// The function that sends the document's address.
    sender: &'static str,
    /// `(file, text)`: the document from its fields to its sender, nothing
    /// between the two adding one.
    built: &'static [(&'static str, &'static str)],
    /// The options those fields write.
    keys: &'static [&'static str],
}

const DOCUMENTS: &[Document] = &[
    Document {
        sender: "control_audio_config",
        built: &[
            (
                "core/src/host/commands/audio.rs",
                "let payload = { let live = state.inner.lock().unwrap(); let a = &live.app; \
                 serde_json::json!({ \"outputDevice\": a.audio.audio_output_device, \
                 \"sampleRate\": a.audio.audio_sample_rate, \"latencyTargetMs\": \
                 a.latency.latency_requested_ms.or(a.latency.latency_target_ms), }) }; \
                 if control_audio_config(state, payload)",
            ),
            // What the sender makes of it.
            (
                "core/src/host/audio_config.rs",
                "let whole = |value: Option<f64>| { value.filter(|v| v.is_finite() && *v > 0.0) \
                 .map(|v| v.round() as u32) }; EffectiveAudioConfig { output_device: \
                 self.output_device.as_ref().map(|d| d.trim().to_string()) \
                 .filter(|d| !d.is_empty()), sample_rate: whole(self.sample_rate), \
                 latency_target_ms: whole(self.latency_target_ms), } }",
            ),
        ],
        keys: &["output_device", "output_sample_rate", "latency_target"],
    },
    Document {
        sender: "control_input_config",
        built: &[(
            "core/src/host/commands/input.rs",
            "let payload = { let live = state.inner.lock().unwrap(); \
             let input = &live.app.live_input; serde_json::json!({ \"mode\": \
             live.app.input_mode, \"liveInput\": { \"node\": input.node, \
             \"description\": input.description, } }) }; control_input_config(state, payload);",
        )],
        keys: &["input_mode", "live_input_node", "live_input_description"],
    },
];

/// The addresses of [`DOCUMENTS`], each named by its sender alone.
const DOCUMENT_ADDRESSES: &[&str] = &["CONTROL_CONFIG_AUDIO", "CONTROL_CONFIG_INPUT"];

/// Generic reads that spell no option's default.
const NOT_OPTIONS: &[(&str, &str)] = &[
    (
        BINAURAL,
        r#"number(doc, &["tracking", "calibrationStep"], "#,
    ),
    (BINAURAL, r#"flag(doc, &["tracking", "axesCalibrated"], "#),
    // Whether the source is that one: no value is "not that one", which says
    // nothing of the default.
    (
        BINAURAL,
        r#"text(doc, &["hrirSource"]).as_deref() == Some("brir")"#,
    ),
    // A closure over a diagnostic metric's own fields.
    ("src/panels/diag_plot.rs", r#"text("tier") == "base""#),
];

/// What a grid field shows without a value.
const GRID_DEFAULT: &str = "let mut value = current.unwrap_or(floor);";

/// `text` without what formatting changes: its white space, but for one space
/// between two words, and the comma that rustfmt puts after the last item of a
/// list it breaks over several lines. String literals are kept as written.
fn compact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c.is_whitespace() {
            rest = rest.trim_start();
            let word = |c: Option<char>| c.is_some_and(|c| c == '_' || c.is_alphanumeric());
            if word(out.chars().last()) && word(rest.chars().next()) {
                out.push(' ');
            }
            continue;
        }
        let len = if c == '"' {
            let bytes = rest.as_bytes();
            let mut k = 1;
            while k < bytes.len() && bytes[k] != b'"' {
                k += if bytes[k] == b'\\' { 2 } else { 1 };
            }
            (k + 1).min(bytes.len())
        } else {
            if matches!(c, ')' | ']' | '}') && out.ends_with(',') {
                out.pop();
            }
            c.len_utf8()
        };
        out.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    out
}

/// A value as the drift lists write it.
fn shown(value: &serde_json::Value) -> String {
    value.as_f64().map_or_else(|| value.to_string(), bound)
}

/// Whether the Studio's literal is the schema's default. A switch the Studio
/// keeps as an integer is off at 0.
fn agrees(studio: &serde_json::Value, schema: &serde_json::Value) -> bool {
    match (studio.as_f64(), schema.as_f64(), schema.as_bool()) {
        (Some(a), Some(b), _) => same(a, b),
        (Some(a), None, Some(on)) => (a != 0.0) == on,
        _ => studio == schema,
    }
}

/// A number, `true`, `false` or a string, spelled whole; `unwrap_or_default()`
/// is the empty string, the panels using it on strings only (on a number or a
/// switch it fails, to be spelled out).
fn parse_literal(text: &str) -> Option<serde_json::Value> {
    match text {
        "true" => return Some(true.into()),
        "false" => return Some(false.into()),
        "unwrap_or_default()" => return Some("".into()),
        _ => {}
    }
    if let Some(number) = parse_number(text) {
        return Some(number.into());
    }
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.contains('"')).then(|| inner.into())
}

/// The literals `source` (compacted) holds at each `{}` of `template`, and the
/// span of the whole match. The template matches once, or it is an error.
fn read_template(
    source: &str,
    template: &str,
) -> Result<(Vec<serde_json::Value>, std::ops::Range<usize>), String> {
    let template = compact(template);
    let parts: Vec<&str> = template.split("{}").collect();
    if parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
        return Err(format!(
            "{template:?} needs a `{{}}`, with text on both sides of each"
        ));
    }
    let mut matches = Vec::new();
    for (start, first) in source.match_indices(parts[0]) {
        let mut end = start + first.len();
        let mut texts = Vec::new();
        for part in &parts[1..] {
            // The literal ends where the text after it starts; one that
            // spans a statement is not this template's.
            let Some(len) = source[end..].find(part) else {
                break;
            };
            if source[end..end + len].contains(';') {
                break;
            }
            texts.push(&source[end..end + len]);
            end += len + part.len();
        }
        if texts.len() == parts.len() - 1 {
            matches.push((texts, start..end));
        }
    }
    let [(texts, span)] = &matches[..] else {
        return Err(format!(
            "{template:?} occurs {} times, not once: quote how it is spelled now",
            matches.len()
        ));
    };
    let values = texts
        .iter()
        .map(|text| parse_literal(text).ok_or_else(|| format!("`{text}` is not a literal")))
        .collect::<Result<_, _>>()?;
    Ok((values, span.clone()))
}

/// The closing bracket of the one at `open`, those inside string literals set
/// aside.
fn call_end(source: &str, open: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let (mut depth, mut k) = (0usize, open);
    while k < bytes.len() {
        match bytes[k] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(k);
                }
            }
            b'"' => {
                k += 1;
                while k < bytes.len() && bytes[k] != b'"' {
                    k += if bytes[k] == b'\\' { 2 } else { 1 };
                }
            }
            _ => {}
        }
        k += 1;
    }
    None
}

/// The method calls chained from `at`: each one's name and arguments, and
/// where the chain ends.
fn chained(source: &str, at: usize) -> (Vec<(&str, &str)>, usize) {
    let mut calls = Vec::new();
    let mut end = at;
    loop {
        let rest = source[end..].trim_start();
        let dot = source.len() - rest.len();
        if !rest.starts_with('.') {
            return (calls, end);
        }
        let name = ident_at(source, dot + 1);
        let open = dot + 1 + name.len();
        if name.is_empty() || !source[open..].starts_with('(') {
            return (calls, end);
        }
        let Some(close) = call_end(source, open) else {
            return (calls, end);
        };
        calls.push((name, source[open + 1..close].trim()));
        end = close + 1;
    }
}

/// Where the compacted `source` reads a value through one of the panels'
/// generic readers and falls back to another: the positions of the reads.
fn generic_fallbacks(source: &str) -> Vec<usize> {
    let mut found = Vec::new();
    for reader in [
        "number",
        "flag",
        "text",
        "option_f64",
        "option_bool",
        "option_str",
    ] {
        for k in word_positions(source, reader) {
            let open = k + reader.len();
            let method = k > 0 && source.as_bytes()[k - 1] == b'.';
            // `painter.text(…)` is no reader, nor is a path's `Help::text(…)`,
            // nor the definition.
            let other = method != reader.starts_with("option_")
                || source[..k].ends_with("::")
                || source[..k].ends_with("fn ");
            if other || !source[open..].starts_with('(') {
                continue;
            }
            // These take the fallback as their last argument.
            if matches!(reader, "number" | "flag") {
                found.push(k);
                continue;
            }
            let Some(close) = call_end(source, open) else {
                continue;
            };
            let (calls, end) = chained(source, close + 1);
            let falls_back = calls
                .iter()
                .any(|(name, _)| name.starts_with("unwrap_or") || name.starts_with("map_or"));
            // `option_bool(k) == Some(true)` is off without a value.
            let compared = source[end..].starts_with("==") || source[end..].starts_with("!=");
            if falls_back || compared {
                found.push(k);
            }
        }
    }
    found.sort_unstable();
    found
}

/// How a widget moves its value.
#[derive(Debug, PartialEq)]
enum Step {
    /// A slider's grid, as written.
    Grid(String),
    /// A drag field's speed, as written, when it gives one.
    Speed(Option<String>),
}

/// The step of the widget whose range's `..=` is at `op`, its function's body
/// starting at `body`: the argument a row helper takes after its range, the one
/// `stepped` takes after its slider, a slider's `.step_by(…)`, or a drag
/// field's `.speed(…)`. Two of them on one widget are refused: the last would
/// win, which this does not work out.
fn step_beside(code: &str, body: usize, op: usize) -> Result<Step, String> {
    let before = &code[body..op];
    let drag = before.rfind("DragValue::new(");
    let own = before.rfind("Slider::new(");
    let helper = FORWARDS
        .iter()
        .filter_map(|(name, _)| word_positions(before, name).last())
        .filter(|&k| before[k + ident_at(before, k).len()..].starts_with('('))
        .filter(|&k| ident_at(before, k) != "stepped")
        .max();
    let mut last = [
        (drag, "DragValue::new("),
        (own, "Slider::new("),
        (helper, ""),
    ];
    last.sort();
    let (Some(at), name) = last[2] else {
        return Err("no slider and no drag field before the range".to_owned());
    };
    let argument = |from: usize| -> String {
        let text = &code[from..];
        let end = text.find([',', ')']).unwrap_or(text.len());
        text[..end].trim().to_owned()
    };
    let one = |steps: Vec<String>, what: &str| match &steps[..] {
        [] => Ok(None),
        [step] => Ok(Some(step.clone())),
        _ => Err(format!("the widget gives {what} {} times", steps.len())),
    };
    let named = |calls: &[(&str, &str)], name: &str| -> Vec<String> {
        calls
            .iter()
            .filter(|(called, _)| *called == name)
            .map(|(_, args)| (*args).to_owned())
            .collect()
    };
    let elsewhere = || "the last known widget before the range does not hold it".to_owned();
    if name.is_empty() {
        let open = body + at + ident_at(before, at).len();
        if call_end(code, open).is_none_or(|close| close < op) {
            return Err(elsewhere());
        }
        let after = op + code[op..].find([',', ')']).unwrap_or(0);
        let step = argument(after + 1);
        if !code[after..].starts_with(',') || step.is_empty() {
            return Err("the slider's row gives no step after its range".to_owned());
        }
        return Ok(Step::Grid(step));
    }
    let start = body + at;
    let close = call_end(code, start + name.len() - 1)
        .ok_or_else(|| "the widget's call does not close".to_owned())?;
    let (mut calls, end) = chained(code, close + 1);
    if end < op {
        return Err(elsewhere());
    }
    if name.starts_with("Drag") {
        return Ok(Step::Speed(one(named(&calls, "speed"), "`.speed(…)`")?));
    }
    let mut steps = Vec::new();
    // `stepped(` may end a line, before or after the slider's `egui::`.
    let head = code[body..start]
        .trim_end()
        .trim_end_matches("egui::")
        .trim_end();
    if head.ends_with("stepped(") && code[end..].trim_start().starts_with(',') {
        let comma = end + code[end..].find(',').expect("just seen");
        steps.push(argument(comma + 1));
        // What is chained on `stepped(…)` itself.
        if let Some(close) = call_end(code, body + head.len() - 1) {
            calls.extend(chained(code, close + 1).0);
        }
    }
    steps.extend(named(&calls, "step_by"));
    one(steps, "a step")?.map(Step::Grid).ok_or_else(|| {
        "the slider gives no step: `stepped(Slider::new(…), step)` or `.step_by(step)`".to_owned()
    })
}

/// That the pairs' widget takes the step its table gives, as it is: the one
/// `.speed(…)` of the field that has [`PAIR_RANGE`] is the loop's `speed`, which
/// its function names nowhere else.
fn pair_step_reaches_widget(scanned: &Scanned) -> Result<(), String> {
    let ranges: Vec<usize> = scanned
        .code
        .match_indices(PAIR_RANGE)
        .map(|(k, _)| k)
        .collect();
    let [range] = ranges[..] else {
        return Err(format!("{} {PAIR_RANGE:?}, not one", ranges.len()));
    };
    let body = functions(scanned)
        .into_iter()
        .find(|f| f.body.contains(&range))
        .ok_or("the pairs' widget is outside any function")?
        .body;
    let op = range + PAIR_RANGE.find("..=").expect("a range");
    match step_beside(&scanned.code, body.start, op)? {
        Step::Speed(Some(speed)) if speed == "speed" => {}
        other => return Err(format!("the pairs' widget takes {other:?}, not `speed`")),
    }
    let code = &scanned.code[body];
    // The loop's pattern, the method and its argument.
    let named = word_positions(code, "speed").count();
    if !compact(code).contains(&compact(PAIR_STEP_FROM)) || named != 3 {
        return Err(format!(
            "`speed` no longer goes from {PAIR_STEP_FROM:?} to the widget as it is"
        ));
    }
    Ok(())
}

/// That each of [`FORWARDS`] still hands its step on unchanged.
fn forwarding_problems(widgets: &Scanned) -> Vec<String> {
    let functions = functions(widgets);
    let mut problems = Vec::new();
    for (name, text) in FORWARDS {
        let found: Vec<&Function> = functions.iter().filter(|f| f.name == *name).collect();
        let [function] = found[..] else {
            problems.push(format!("{} `fn {name}`, not one", found.len()));
            continue;
        };
        let code = &widgets.code[function.body.clone()];
        if !compact(code).contains(&compact(text)) || word_positions(code, "step").count() != 1 {
            problems.push(format!(
                "`fn {name}` no longer hands its step on by {text:?} alone: check that the \
                 grid is still the step a panel passes, then quote how it does now"
            ));
        }
    }
    problems
}

/// The step of a row's widget in the option's unit, `None` where there is
/// nothing to compare.
fn read_step(
    row: &UiRow,
    float: bool,
    files: &BTreeMap<String, Scanned>,
) -> Result<Option<f64>, String> {
    let literal = |text: &str| {
        parse_number(text)
            .ok_or_else(|| format!("the step `{text}` is not a literal: write the schema's step"))
    };
    let (anchor, unit) = match row.bounds {
        Bounds::Widget { anchor, unit } | Bounds::Upper { anchor, unit } => (anchor, unit),
        Bounds::Pair { .. } => {
            let (_, file, text) = PAIR_STEPS
                .iter()
                .find(|(key, ..)| *key == row.key)
                .ok_or("PAIR_STEPS does not say where its step is")?;
            let scanned = studio_file(files, file)?;
            pair_step_reaches_widget(scanned).map_err(|e| format!("{file}: {e}"))?;
            let (values, _) = read_template(&compact(&scanned.text), text)?;
            return Ok(values[0].as_f64());
        }
        // Integers in a drag field without a speed.
        Bounds::Grid { .. } => return Ok(None),
        Bounds::Unchecked(_) => unreachable!("not read"),
    };
    // The anchor is there once, and the last range before it is the row's.
    read_bounds(row, files)?;
    let scanned = studio_file(files, &format!("src/{}", row.file))?;
    let at = scanned.text.find(anchor).expect("read_bounds found it");
    let body = functions(scanned)
        .into_iter()
        .find(|f| f.body.contains(&at))
        .expect("read_bounds found it")
        .body
        .start;
    let op = body
        + scanned.code[body..at]
            .rfind("..=")
            .expect("read_bounds found it");
    match step_beside(&scanned.code, body, op)? {
        Step::Grid(text) => Ok(Some(unit.to_option(literal(&text)?))),
        // An integer's drag speed is how fast it moves, not its step.
        Step::Speed(_) if !float => Ok(None),
        Step::Speed(Some(text)) => Ok(Some(unit.to_option(literal(&text)?))),
        Step::Speed(None) => Err("the drag field gives no `.speed(…)`".to_owned()),
    }
}

/// A file under `omniphony-studio-egui/`.
fn studio_file<'a>(
    files: &'a BTreeMap<String, Scanned>,
    file: &str,
) -> Result<&'a Scanned, String> {
    files
        .get(&format!("omniphony-studio-egui/{file}"))
        .ok_or_else(|| format!("omniphony-studio-egui/{file} does not exist"))
}

fn studio_files() -> BTreeMap<String, Scanned> {
    let mut files = scanned_files(STUDIO_UI);
    files.extend(scanned_files(STUDIO_CORE));
    files
}

/// What differs, and in how many places.
type Found = BTreeMap<[String; 4], usize>;

/// Both ways between what differs and what is recorded.
fn compare(
    list: &str,
    known: &[Drift],
    found: &Found,
    unread: &BTreeSet<&str>,
    problems: &mut Vec<String>,
) {
    let mut recorded = Found::new();
    for &(file, key, studio, schema) in known {
        *recorded
            .entry([file, key, studio, schema].map(str::to_owned))
            .or_default() += 1;
    }
    for (entry, places) in found {
        let [file, key, studio, schema] = entry;
        let listed = recorded.get(entry).copied().unwrap_or(0);
        if *places > listed {
            problems.push(format!(
                "{file}: `{key}` is {studio} in the Studio and {schema} in the schema, at \
                 {places} place(s) where {list} has {listed}: write the schema's ({list} only \
                 shrinks)"
            ));
        }
    }
    for (entry, listed) in &recorded {
        let [file, key, studio, schema] = entry;
        let places = found.get(entry).copied().unwrap_or(0);
        if places < *listed && !unread.contains(key.as_str()) {
            problems.push(format!(
                "{list} records {file}: `{key}` as {studio} against {schema} at {listed} place(s), \
                 which is so at {places} now: remove the entry if the two agree, or \
                 decide which side is right"
            ));
        }
    }
}

#[test]
fn studio_widget_steps_follow_the_schema() {
    let schema = published_schema();
    let files = studio_files();
    let mut problems = Vec::new();
    let mut found = Found::new();
    let mut unread = BTreeSet::new();
    let mut compared = 0;
    for row in UI_ROWS {
        if matches!(row.bounds, Bounds::Unchecked(_)) {
            continue;
        }
        if UNCHECKED_STEPS
            .iter()
            .any(|(file, key, _)| (*file, *key) == (row.file, row.key))
        {
            continue;
        }
        let published = schema
            .get(row.key)
            .and_then(|entry| entry.get("step"))
            .and_then(serde_json::Value::as_f64);
        match read_step(row, published.is_some(), &files) {
            Ok(Some(step)) => {
                compared += 1;
                let published = published.unwrap_or(1.0);
                if !same(step, published) {
                    *found
                        .entry([
                            row.file.to_owned(),
                            row.key.to_owned(),
                            bound(step),
                            bound(published),
                        ])
                        .or_default() += 1;
                }
            }
            Ok(None) => {}
            Err(problem) => {
                problems.push(format!("{}: `{}`: {problem}", row.file, row.key));
                unread.insert(row.key);
            }
        }
    }
    for (file, key, why) in UNCHECKED_STEPS {
        let row = UI_ROWS
            .iter()
            .find(|row| (row.file, row.key) == (*file, *key));
        if why.is_empty() || row.is_none_or(|row| matches!(row.bounds, Bounds::Unchecked(_))) {
            problems.push(format!(
                "UNCHECKED_STEPS lists `{key}` in {file}, which has no checked range (or no \
                 reason)"
            ));
        }
    }
    for (key, ..) in PAIR_STEPS {
        if !UI_ROWS
            .iter()
            .any(|row| row.key == *key && matches!(row.bounds, Bounds::Pair { .. }))
        {
            problems.push(format!("PAIR_STEPS lists `{key}`, which is no `pair` row"));
        }
    }
    compare(
        "KNOWN_STEP_DRIFT",
        KNOWN_STEP_DRIFT,
        &found,
        &unread,
        &mut problems,
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let widgets = studio_file(&files, "src/ui/widgets.rs").expect("the row helpers");
    let problems = forwarding_problems(widgets);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(compared >= 20, "only {compared} steps read: the scan broke");
}

/// What no longer holds of [`DOCUMENTS`] in the Studio's compacted `sources`:
/// a document built otherwise, or somewhere else too.
fn document_problems(sources: &BTreeMap<&str, String>) -> Vec<String> {
    let uses = |word: &str| -> usize {
        sources
            .values()
            .map(|source| word_positions(source, word).count())
            .sum()
    };
    let mut problems = Vec::new();
    for Document {
        sender,
        built,
        keys,
    } in DOCUMENTS
    {
        for (file, text) in *built {
            let source = sources.get(format!("omniphony-studio-egui/{file}").as_str());
            if !source.is_some_and(|source| source.contains(&compact(text))) {
                problems.push(format!(
                    "{file}: the document that writes {keys:?} is built otherwise: quote it in \
                     DOCUMENTS, with the option each of its fields writes"
                ));
            }
        }
        // Its definition and its call.
        let named = uses(sender);
        if named != 2 {
            problems.push(format!(
                "`{sender}` is named {named} times, not twice: list in DOCUMENTS what else it sends"
            ));
        }
    }
    for address in DOCUMENT_ADDRESSES {
        let named = uses(address);
        if named != 1 {
            problems.push(format!(
                "`{address}` is named {named} times, not by its sender alone: list in DOCUMENTS \
                 what else is sent there"
            ));
        }
    }
    problems
}

#[test]
fn studio_defaults_follow_the_schema() {
    let schema = published_schema();
    let files = studio_files();
    let sources: BTreeMap<&str, String> = files
        .iter()
        .map(|(path, scanned)| (path.as_str(), compact(&scanned.text)))
        .collect();
    let source_of = |file: &str| sources.get(format!("omniphony-studio-egui/{file}").as_str());

    let mut problems = Vec::new();
    let mut found = Found::new();
    let mut unread = BTreeSet::new();
    let mut spans: BTreeMap<&str, Vec<std::ops::Range<usize>>> = BTreeMap::new();
    let mut check = |file: &str, key: &str, value: &serde_json::Value| -> Option<String> {
        let (option, item) = match key.strip_suffix(']').and_then(|k| k.split_once('[')) {
            Some((option, item)) => (option, item.parse::<usize>().ok()),
            None => (key, None),
        };
        let default = schema.get(option).and_then(|entry| entry.get("default"));
        let default = match item {
            Some(item) => default.and_then(|value| value.get(item)),
            None => default,
        };
        let Some(default) = default else {
            return Some(format!(
                "DEFAULTS names `{key}`, which is no registry option"
            ));
        };
        let unset = default.is_null()
            && UNSET
                .iter()
                .any(|(option, literal, ..)| *option == key && value.as_f64() == Some(*literal));
        if !unset && !agrees(value, default) {
            *found
                .entry([
                    file.to_owned(),
                    key.to_owned(),
                    shown(value),
                    shown(default),
                ])
                .or_default() += 1;
        }
        None
    };

    for Spelled { file, keys, text } in DEFAULTS {
        let read = source_of(file)
            .ok_or_else(|| "no such file".to_owned())
            .and_then(|source| read_template(source, text))
            .and_then(|(values, span)| {
                if values.len() == keys.len() {
                    Ok((values, span))
                } else {
                    Err(format!("{} `{{}}` for {} keys", values.len(), keys.len()))
                }
            });
        match read {
            Ok((values, span)) => {
                spans.entry(file).or_default().push(span);
                for (key, value) in keys.iter().zip(&values) {
                    problems.extend(check(file, key, value));
                }
            }
            Err(problem) => {
                problems.push(format!("{file}: the default of {keys:?}: {problem}"));
                unread.extend(keys.iter().copied());
            }
        }
    }

    // The grids: each field shows the floor its caller passes.
    for row in UI_ROWS {
        let Bounds::Grid { sender } = row.bounds else {
            continue;
        };
        let file = format!("src/{}", row.file);
        let floor = studio_file(&files, &file).and_then(|scanned| {
            let shows_floor = functions(scanned).iter().any(|f| {
                f.name == GRID_FN
                    && compact(&scanned.code[f.body.clone()]).contains(&compact(GRID_DEFAULT))
            });
            if !shows_floor {
                return Err(format!("`fn {GRID_FN}` no longer spells {GRID_DEFAULT:?}"));
            }
            grid_floor(scanned, &file, row.key, sender)
        });
        match floor {
            Ok(floor) => problems.extend(check(&file, row.key, &floor.into())),
            Err(problem) => {
                problems.push(format!("{file}: `{}`: {problem}", row.key));
                unread.insert(row.key);
            }
        }
    }

    // Every option the UI writes has its default held, or a reason.
    let constants = contract_constants();
    let dedicated = dedicated_addresses(&constants);
    let keys: BTreeSet<String> = schema.keys().cloned().collect();
    let (core, _) = core_writes(&constants, &dedicated, &keys);
    let written: BTreeSet<String> = ui_writes(&core, &keys)
        .into_keys()
        .map(|(_, key)| key)
        .chain(
            DOCUMENTS
                .iter()
                .flat_map(|document| document.keys)
                .map(|key| (*key).to_owned()),
        )
        .collect();
    problems.extend(document_problems(&sources));
    assert!(
        written.len() >= 60,
        "only {} options written by the UI: the scan broke",
        written.len()
    );
    let held: BTreeSet<&str> = DEFAULTS
        .iter()
        .flat_map(|d| d.keys)
        .map(|key| key.split('[').next().expect("a first part"))
        .chain(
            UI_ROWS
                .iter()
                .filter(|row| matches!(row.bounds, Bounds::Grid { .. }))
                .map(|row| row.key),
        )
        .collect();
    let excused: BTreeSet<&str> = NOT_HELD.iter().map(|(key, _)| *key).collect();
    for key in &written {
        if held.contains(key.as_str()) == excused.contains(key.as_str()) {
            problems.push(format!(
                "the Studio writes `{key}`: quote in DEFAULTS the default its widget spells, \
                 or say in NOT_HELD why there is none to quote, and not both"
            ));
        }
    }
    for (key, why) in NOT_HELD {
        if !written.contains(*key) || why.is_empty() {
            problems.push(format!(
                "NOT_HELD lists `{key}`, which the Studio does not write (or no reason)"
            ));
        }
    }

    // Every fallback read through a generic reader is one of those above.
    let mut generic = 0;
    for (path, source) in &sources {
        let Some(file) = path
            .strip_prefix("omniphony-studio-egui/")
            .filter(|file| file.starts_with("src/"))
        else {
            continue;
        };
        for k in generic_fallbacks(source) {
            generic += 1;
            let held = spans
                .get(file)
                .is_some_and(|spans| spans.iter().any(|span| span.contains(&k)));
            let other = NOT_OPTIONS
                .iter()
                .any(|(f, text)| *f == file && source[k..].starts_with(&compact(text)));
            if !held && !other {
                let shown: String = source[k..].chars().take(80).collect();
                problems.push(format!(
                    "{file}: `{shown}…` falls back to a default DEFAULTS does not quote"
                ));
            }
        }
    }
    // Every value the model starts with is one of those above.
    let model = source_of(MODEL).expect("the Studio's model");
    let mut starting = 0;
    let mut state: BTreeSet<&str> = BTreeSet::new();
    for opening in MODEL_STARTS.iter().map(|text| compact(text)) {
        let start = model
            .find(&opening)
            .unwrap_or_else(|| panic!("{MODEL} no longer spells {opening:?}"));
        let open = start + opening.len() - 1;
        let end = call_end(model, open).expect("the function's end");
        for (k, _) in model[open..end].match_indices("Some(") {
            let k = open + k;
            starting += 1;
            let listed = MODEL_STATE.iter().find(|text| {
                model[..k + "Some(".len()]
                    .strip_suffix(compact(text).as_str())
                    .is_some_and(|before| before.ends_with([',', '{']))
            });
            state.extend(listed);
            if listed.is_none() && !spans[MODEL].iter().any(|span| span.contains(&k)) {
                let field = model[..k].rfind([',', '{']).map_or(0, |at| at + 1);
                problems.push(format!(
                    "{MODEL}: the model starts with `{}…`: quote it in DEFAULTS if it is an \
                     option's, or list it in MODEL_STATE",
                    model[field..].chars().take(60).collect::<String>()
                ));
            }
        }
    }
    for text in MODEL_STATE.iter().filter(|text| !state.contains(*text)) {
        problems.push(format!(
            "MODEL_STATE lists {text:?}, which the model no longer starts with"
        ));
    }
    assert!(
        starting >= 4,
        "only {starting} first values: the scan broke"
    );
    for (key, _, file, text) in UNSET {
        if !source_of(file).is_some_and(|source| source.contains(&compact(text))) {
            problems.push(format!(
                "UNSET quotes {text:?} for `{key}`, gone from {file}: quote how it is spelled now"
            ));
        }
    }
    for (file, text) in NOT_OPTIONS {
        if !source_of(file).is_some_and(|source| source.contains(&compact(text))) {
            problems.push(format!("NOT_OPTIONS quotes {text:?}, gone from {file}"));
        }
    }

    compare(
        "KNOWN_DEFAULT_DRIFT",
        KNOWN_DEFAULT_DRIFT,
        &found,
        &unread,
        &mut problems,
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(
        generic >= 25,
        "only {generic} generic reads: the scan broke"
    );
}

#[test]
fn a_field_added_to_a_document_is_found() {
    let files = studio_files();
    let sources: BTreeMap<&str, String> = files
        .iter()
        .map(|(path, scanned)| (path.as_str(), compact(&scanned.text)))
        .collect();
    assert_eq!(document_problems(&sources), Vec::<String>::new());
    for Document { sender, built, .. } in DOCUMENTS {
        let (file, text) = built[0];
        let path = format!("omniphony-studio-egui/{file}");
        let edited = |from: &str, to: &str| {
            let mut sources = sources.clone();
            let source = sources.get_mut(path.as_str()).expect("a command file");
            assert!(source.contains(from), "{from}");
            *source = source.replacen(from, to, 1);
            document_problems(&sources)
        };
        let text = compact(text);
        // In the literal, or put in afterwards.
        for (from, to) in [
            ("json!({", "json!({\"more\":a.more,"),
            ("})};", "})};payload[\"more\"]=more;"),
        ] {
            let more = text.replacen(from, to, 1);
            assert_eq!(edited(&text, &more).len(), 1, "{file}: {to}");
        }
        let again = format!("fn other(){{{sender}(state,json!({{}}));}}fn {sender}(");
        assert_eq!(
            edited(&format!("fn {sender}("), &again).len(),
            1,
            "{file}: a second document"
        );
    }
    // Zero is "unset" for the rate alone, the schema giving none.
    let schema = published_schema();
    for (key, ..) in UNSET {
        assert!(schema[*key]["default"].is_null(), "{key}");
    }
}

#[test]
fn steps_are_read_beside_their_range() {
    let step = |code: &str| step_beside(code, 0, code.rfind("..=").expect("a range"));
    let grid = |text: &str| Ok(Step::Grid(text.to_owned()));
    assert_eq!(
        step("value_slider_help(ui, t, h, &mut v, 0.0..=2.0, 0.05, |v| f(v))"),
        grid("0.05")
    );
    assert_eq!(
        step("ui.add(stepped(egui::Slider::new(&mut v, 0.0..=2.0), 0.01).show_value(false));"),
        grid("0.01")
    );
    assert_eq!(
        step(
            "ui.add(widgets::stepped(egui::Slider::new(&mut v, 0.0..=2.0).logarithmic(true), 0.01));"
        ),
        grid("0.01")
    );
    assert_eq!(
        step("ui.add(egui::Slider::new(&mut v, 0.0..=2.0).show_value(false).step_by(0.2));"),
        grid("0.2")
    );
    assert!(step("ui.add(egui::Slider::new(&mut v, 0.0..=2.0));").is_err());
    assert_eq!(
        step("ui.add(widgets::stepped(\n    egui::Slider::new(&mut v, 0.0..=2.0),\n    0.01,\n));"),
        grid("0.01")
    );
    // Two steps, or two speeds: the last would win.
    for twice in [
        "ui.add(stepped(egui::Slider::new(&mut v, 0.0..=2.0), 0.01).step_by(0.5));",
        "ui.add(stepped(egui::Slider::new(&mut v, 0.0..=2.0).step_by(0.5), 0.01));",
        "ui.add(egui::DragValue::new(&mut v).speed(0.1).range(0.0..=2.0).speed(1.0));",
        "ui.add(widgets::stepped(\n    egui::Slider::new(&mut v, 0.0..=2.0).step_by(0.5),\n    0.01,\n));",
    ] {
        assert!(step(twice).is_err_and(|e| e.contains("2 times")), "{twice}");
    }
    let speed = |text: Option<&str>| Ok(Step::Speed(text.map(str::to_owned)));
    assert_eq!(
        step("ui.add(egui::DragValue::new(&mut v).speed(0.1).range(0.0..=2.0));"),
        speed(Some("0.1"))
    );
    assert_eq!(
        step("ui.add(egui::DragValue::new(&mut v).range(0.0..=2.0).speed(0.1));"),
        speed(Some("0.1"))
    );
    // Another field's speed is not this one's.
    assert_eq!(
        step("ui.add(egui::DragValue::new(&mut v).range(0..=2)).x(D.speed(0.1));"),
        speed(None)
    );
    // The nearest widget owns the range.
    assert_eq!(
        step(
            "a(DragValue::new(&mut v).speed(0.1)); value_slider(ui, t, &mut w, 0.0..=2.0, 0.5, f);"
        ),
        grid("0.5")
    );
    // A helper this does not know does not take the previous widget's place.
    for unknown in [
        "value_slider(ui, t, &mut v, 0.0, 1.0, f); other_help(ui, t, &mut w, 0.0..=2.0, 0.5);",
        "a(DragValue::new(&mut v).speed(0.1)); other_help(ui, t, &mut w, 0.0..=2.0, 0.5);",
    ] {
        assert!(
            step(unknown).is_err_and(|e| e.contains("does not hold")),
            "{unknown}"
        );
    }
}

#[test]
fn defaults_are_read_where_a_template_matches_once() {
    let source = compact("let a = x.unwrap_or(1.5); let b = [y(0, 2), y(1, -3.0)]; z(\"on\")");
    let read = |template: &str| read_template(&source, template).map(|(values, _)| values);
    assert_eq!(read("x.unwrap_or( {} )"), Ok(vec![1.5.into()]));
    assert_eq!(
        read("[y(0, {}), y(1, {})]"),
        Ok(vec![2.0.into(), (-3.0).into()])
    );
    assert_eq!(read("z({})"), Ok(vec!["on".into()]));
    // Twice, never, across a statement, not a literal, nothing to end it.
    assert!(read("y({},").is_err_and(|e| e.contains("2 times")));
    assert!(read("w({})").is_err_and(|e| e.contains("0 times")));
    assert!(read("x.unwrap_or({}]").is_err_and(|e| e.contains("0 times")));
    assert!(read("b = [{}]").is_err_and(|e| e.contains("not a literal")));
    assert!(read("x.unwrap_or({}").is_err_and(|e| e.contains("both sides")));

    let off = serde_json::Value::from(0.0);
    assert!(agrees(&off, &false.into()) && !agrees(&off, &true.into()));
    assert!(!agrees(&off, &serde_json::Value::Null));
    assert!(!agrees(&"exact".into(), &"balanced".into()));

    // What a string holds is not formatting.
    let spaced = compact("a.unwrap_or( \"Off \" , )");
    assert_eq!(
        read_template(&spaced, "a.unwrap_or({})").map(|(values, _)| values),
        Ok(vec!["Off ".into()])
    );
    assert_eq!(compact("if  text(\n a , )"), "if text(a)");
    // A call rustfmt broke over several lines is the same text.
    let broken = compact("number(\n    doc,\n    &[\"a\", \"b\"],\n    2.0,\n)");
    assert_eq!(
        read_template(&broken, "number(doc, &[\"a\", \"b\"], {})").map(|(values, _)| values),
        Ok(vec![2.0.into()])
    );
}

#[test]
fn a_generic_reader_with_a_fallback_is_found_however_it_falls_back() {
    for read in [
        "number(doc, &[\"a\"], 1.0)",
        "flag(self.doc(), &[\"a\"], true)",
        "text(doc, &[\"b\"]).unwrap_or_else(|| c)",
        "live.option_f64(KEY).unwrap_or(2.0)",
        "live.option_f64(KEY).map_or(3.0, |v| v)",
        "live.option_f64(KEY).filter(|v| *v > 0.0).unwrap_or(3.0)",
        "live.option_bool(KEY).unwrap_or_default()",
        "live.option_bool(KEY) == Some(true)",
        "live.option_str(\"a(\").unwrap_or(D)",
        "if text(doc, &[\"b\"]).as_deref().unwrap_or(\"c\") == \"c\" {}",
        "if flag(doc, &[\"b\"], true) {}",
        "return number(doc, &[\"b\"], 1.0)",
    ] {
        assert_eq!(generic_fallbacks(&compact(read)).len(), 1, "{read}");
    }
    for other in [
        "fn number(doc: Doc, path: &[&str], fallback: f64) -> f64 {}",
        "live.option_str(KEY).map(f)",
        "if let Some(error) = text(doc, &[\"b\"]) {}",
        "painter.text(at, size).unwrap_or(1)",
        "live.option_str(\"a(",
    ] {
        assert_eq!(generic_fallbacks(&compact(other)).len(), 0, "{other}");
    }
}
