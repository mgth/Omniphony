//! The Binaural tab of the renderer panel (`controls/binaural.js`): the HRTF
//! source and its parametric variants, distance, the simulated listening
//! room, and head tracking. Drawn while the output is the headphones.
//!
//! The renderer's `/omniphony/state/binaural` document is passed through as
//! JSON, so the panel reads it by key rather than through a typed mirror, the
//! way the web does. Nothing here is written optimistically: a slider moves
//! its own readout and sends, and the renderer's echo is what sticks.

use egui::{RichText, Ui};

use crate::app::StudioSpike;
use crate::host::commands::SharedState;
use crate::host::commands::binaural as cmd;
use crate::i18n::{t, tf};
use crate::model::binaural::{
    DEFAULT_SONY_PORT, HRIR_SOURCES, HelperState, HelperStatus, OutputMode, TrackingSource,
    hrir_source_offered, last_hrir_file, sony_port,
};
use crate::ui::group::Group;
use crate::ui::{theme, widgets};

/// The settings of the parametric HRTF sources, as the sliders hold them. They
/// travel inside the source string, and the renderer reports those of the
/// source that plays only: this keeps the others' until the session or the
/// profile changes, or this Studio asks for a profile operation.
pub struct ParametricHrtf {
    pinna_preset: String,
    pinna_d_scale: f32,
    pinna_depth: f32,
    prtf_depth: f32,
    prtf_freq_scale: f32,
    /// The renderer's last echo, so that a new one is adopted once.
    seen: Option<serde_json::Value>,
}

impl Default for ParametricHrtf {
    /// What the renderer takes for a parameter the source string leaves out.
    fn default() -> Self {
        Self {
            pinna_preset: "pbnh".to_owned(),
            pinna_d_scale: 100.0,
            pinna_depth: 100.0,
            prtf_depth: 100.0,
            prtf_freq_scale: 100.0,
            seen: None,
        }
    }
}

impl ParametricHrtf {
    /// Take the settings the renderer echoes (`hrirParams`) when they change:
    /// at connect, after a profile switch or a reload. Without it the sliders
    /// showed their defaults over a saved setup, and touching one sent the
    /// defaults of the others. During a drag the echo is what was just sent,
    /// so nothing fights the slider.
    fn adopt(&mut self, doc: Option<&serde_json::Value>) {
        let Some(params) = doc
            .and_then(|d| d.get("hrirParams"))
            .filter(|p| p.is_object())
        else {
            return;
        };
        if self.seen.as_ref() == Some(params) {
            return;
        }
        self.seen = Some(params.clone());
        let pct = |key: &str| params.get(key).and_then(serde_json::Value::as_f64);
        if let Some(preset) = params.get("preset").and_then(serde_json::Value::as_str) {
            self.pinna_preset = preset.to_owned();
            if let Some(v) = pct("dScalePct") {
                self.pinna_d_scale = v as f32;
            }
            if let Some(v) = pct("depthPct") {
                self.pinna_depth = v as f32;
            }
        } else {
            if let Some(v) = pct("freqScalePct") {
                self.prtf_freq_scale = v as f32;
            }
            if let Some(v) = pct("depthPct") {
                self.prtf_depth = v as f32;
            }
        }
    }

    /// `source` as it is sent: the parametric ones encode their settings.
    fn source(&self, source: &str) -> String {
        match source {
            "pinna" => format!(
                "pinna:{}:{}:{}",
                self.pinna_preset,
                self.pinna_d_scale.round() as i64,
                self.pinna_depth.round() as i64
            ),
            "prtf" => format!(
                "prtf:{}:{}",
                self.prtf_freq_scale.round() as i64,
                self.prtf_depth.round() as i64
            ),
            other => other.to_owned(),
        }
    }
}

/// Not once the profile changed in this frame: the parametric sources carry the
/// settings of the one it was drawn for.
fn send_source(host: &SharedState, edits: &crate::ui::profile_edits::ProfileEdits, source: &str) {
    let value = edits.hrtf.source(source);
    edits.commit(host, || cmd::choose_hrir_source(host, value));
}

/// Which measured head orientations of a BRIR stay resident, as the
/// renderer reports it (`auto` follows the head-tracking address).
const BRIR_TRACKING: &[(&str, &str)] = &[
    ("auto", "binaural.brirHeadTracking.auto"),
    ("on", "binaural.brirHeadTracking.on"),
    ("off", "binaural.brirHeadTracking.off"),
];

const TRACK_FORMATS: &[(&str, &str)] = &[
    ("auto", "common.auto"),
    ("quat", "binaural.trackFormat.quat"),
    ("rotvec", "binaural.trackFormat.rotvec"),
    ("euler", "binaural.trackFormat.euler"),
];

/// The three axes the calibration walks through.
const CALIBRATION_STEPS: &[&str] = &["front", "left", "up"];

/// Read a number out of the binaural document.
fn number(doc: Option<&serde_json::Value>, path: &[&str], fallback: f64) -> f64 {
    let mut cursor = doc;
    for key in path {
        cursor = cursor.and_then(|v| v.get(key));
    }
    cursor.and_then(|v| v.as_f64()).unwrap_or(fallback)
}

fn flag(doc: Option<&serde_json::Value>, path: &[&str], fallback: bool) -> bool {
    let mut cursor = doc;
    for key in path {
        cursor = cursor.and_then(|v| v.get(key));
    }
    cursor.and_then(|v| v.as_bool()).unwrap_or(fallback)
}

/// Which binaural path the renderer runs, as the state describes it. Each
/// path consumes a different set of the tab's fields (see `binaural_tab`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum BinauralPath {
    /// Every object through its own HRTF pair.
    Direct,
    /// The virtual speaker layout, each speaker through an HRTF pair.
    Cascaded,
    /// The virtual speaker layout through a measured room (a `brir` source,
    /// which forces the virtual-speaker path).
    Brir,
}

impl BinauralPath {
    fn of(doc: Option<&serde_json::Value>) -> Self {
        if text(doc, &["hrirSource"]).as_deref() == Some("brir") {
            return Self::Brir;
        }
        match text(doc, &["modeEffective"])
            .or_else(|| text(doc, &["mode"]))
            .as_deref()
        {
            Some("cascaded") => Self::Cascaded,
            _ => Self::Direct,
        }
    }
}

fn text(doc: Option<&serde_json::Value>, path: &[&str]) -> Option<String> {
    let mut cursor = doc;
    for key in path {
        cursor = cursor.and_then(|v| v.get(key));
    }
    cursor
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
        .filter(|s| !s.is_empty())
}

impl StudioSpike {
    pub(crate) fn binaural_tab(&mut self, ui: &mut Ui) {
        let doc = {
            let live = self.host.read();
            live.app.binaural.clone()
        };
        let doc = doc.as_ref();
        self.profile_edits.hrtf.adopt(doc);
        // What each group feeds, from the renderer's binaural stage:
        // - Direct and Cascaded run the HRTF stage, which reads every group
        //   (the source and its shaping, the distance cues, the synthetic
        //   room, the head pose);
        // - a measured room (BRIR) reads its own file options and the head
        //   pose only — the measurement is the distance, the reflections and
        //   the tail, so those groups are not drawn;
        // - with the output on the speakers nothing here renders, and the
        //   renderer section does not draw the tab (`RendererTab::on_path`).
        let path = BinauralPath::of(doc);
        self.hrtf_block(ui, doc, path, true);
        // Every headphone path plays the LFE, the measured room's included.
        self.lfe_block(ui);
        if path != BinauralPath::Brir {
            self.distance_block(ui, doc, path);
            self.room_block(ui, doc);
        }
        self.tracking_block(ui, doc);
    }

    /// The Essentials view's HRTF group: the source, its file and what was
    /// loaded, without the rows that shape it.
    pub(crate) fn essentials_hrtf(&mut self, ui: &mut Ui) {
        let doc = {
            let live = self.host.read();
            live.app.binaural.clone()
        };
        let doc = doc.as_ref();
        self.profile_edits.hrtf.adopt(doc);
        self.hrtf_block(ui, doc, BinauralPath::of(doc), false);
    }

    /// The HRTF group; `full: false` leaves out the shaping rows.
    fn hrtf_block(
        &mut self,
        ui: &mut Ui,
        doc: Option<&serde_json::Value>,
        path: BinauralPath,
        full: bool,
    ) {
        let source = text(doc, &["hrirSource"]).unwrap_or_else(|| "saf".to_owned());
        let effective = text(doc, &["hrirEffective"]);
        // The source select and, for a SOFA file, its Browse button: only
        // reachable while a SOFA file is what the renderer would use — picking
        // one otherwise would download a file nothing plays.
        let mut chosen = source.clone();
        let mut browse = false;
        let mut browse_brir = false;
        Group::new("HRTF")
            .help("help.binaural.hrtf")
            .actions(|ui| {
                if source == "sofa" {
                    browse = ui
                        .button(t("backend.file.browse"))
                        .on_hover_text(t("binaural.sofaBrowseTitle"))
                        .clicked();
                }
                if source == "brir" {
                    // A room response is a local file of the renderer's:
                    // the native picker, not the HRTF database browser.
                    browse_brir = ui
                        .button(t("backend.file.browse"))
                        .on_hover_text(t("binaural.brirBrowseTitle"))
                        .clicked();
                }
                widgets::bounded_combo(ui, 160.0, |ui, w| {
                    egui::ComboBox::from_id_salt("hrir-source")
                        .selected_text(t(HRIR_SOURCES
                            .iter()
                            .find(|(id, _)| *id == source)
                            .map(|(_, key)| *key)
                            .unwrap_or("binaural.hrtfSource.kemar")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            // The output mode says which sources apply: a
                            // measured room is listed under the virtual room
                            // only (`hrir_source_offered`).
                            for (id, key) in HRIR_SOURCES {
                                if !hrir_source_offered(doc, id) {
                                    continue;
                                }
                                let entry =
                                    ui.selectable_value(&mut chosen, (*id).to_owned(), t(key));
                                // A file source names the file it reopens.
                                if let Some(name) = last_hrir_file(doc, id) {
                                    entry
                                        .on_hover_text(tf("binaural.lastFile", &[("name", &name)]));
                                }
                            }
                        })
                });
            })
            .show(ui, |ui| {
                self.hrtf_rows(ui, doc, path, &source, effective.as_deref(), full)
            });
        if chosen != source {
            self.send_hrir_source(&chosen);
        }
        if browse {
            self.open_sofa_browser();
        }
        if browse_brir {
            self.pick_files(
                ui.ctx(),
                crate::ui::file_dialogs::Purpose::Brir,
                &["sofa".to_owned()],
            );
        }
    }

    /// The HRTF group's inset: what was loaded, the EQ, the head, the update
    /// lattice, and the parametric sources' own settings — or, for a measured
    /// room, its file, status and options alone: the EQ, the head radius and
    /// the lattice shape the HRTF stage, which a room response bypasses.
    fn hrtf_rows(
        &mut self,
        ui: &mut Ui,
        doc: Option<&serde_json::Value>,
        path: BinauralPath,
        source: &str,
        effective: Option<&str>,
        full: bool,
    ) {
        if path == BinauralPath::Brir {
            // A room response has its own status: the HRIR grid's effective
            // source is the direct path's KEMAR meanwhile, not a fallback.
            self.brir_rows(ui, doc);
            widgets::note(ui, t("binaural.brirMeasuredNote"));
            return;
        }
        // The renderer says what it actually loaded; a fallback means the
        // requested source did not work.
        if let Some(effective) = effective
            && effective != source
        {
            let line = tf("binaural.hrtfFallback", &[("effective", effective)]);
            let mut label = ui.label(
                RichText::new(line)
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::WARN),
            );
            if let Some(error) = text(doc, &["hrirError"]) {
                label = label.on_hover_text(error);
            }
            let _ = label;
        } else if source == "sofa" {
            // The path is its own field: `hrirSource` is the bare word "sofa"
            // once the renderer has parsed the `sofa:<path>` control, so the
            // file name has to come from `hrtfSofaPath`.
            let path = text(doc, &["hrtfSofaPath"]);
            match path {
                Some(path) => {
                    let name = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_owned();
                    ui.label(
                        RichText::new(format!("File: {name}"))
                            .size(theme::FONT_SIZE_SMALL)
                            .color(theme::TEXT_MUTED),
                    )
                    .on_hover_text(path);
                }
                None => {
                    ui.label(
                        RichText::new(
                            "No SOFA file selected — using the embedded KEMAR until you pick \
                             one (Browse…).",
                        )
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::WARN),
                    );
                }
            }
        }

        // Where a measured room is chosen: under the virtual room, the one
        // headphone path that can render it.
        if !OutputMode::virtual_room(doc) {
            widgets::note(ui, t("binaural.brirUnderVirtualRoom"));
        }

        if !full {
            return;
        }
        let mut eq = flag(doc, &["diffuseFieldEq"], true);
        if widgets::switch_row_help(
            ui,
            t("binaural.diffuseFieldEq"),
            "help.binaural.diffuseFieldEq",
            &mut eq,
        ) {
            cmd::control_binaural_diffuse_field_eq(&self.host, i32::from(eq));
        }

        // The head radius travels in metres; the slider is in centimetres.
        let mut radius_cm = (number(doc, &["headRadiusM"], 0.0875) * 100.0) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.headRadius"),
            "help.binaural.headRadius",
            &mut radius_cm,
            5.0..=15.0,
            0.1,
            |v| format!("{v:.1}"),
        ) {
            cmd::control_binaural_head_radius(&self.host, radius_cm / 100.0);
        }

        let lattice = {
            let live = self.host.read();
            live.option_str("hrir_update_lattice")
                .unwrap_or_else(|| "balanced".to_owned())
        };
        let lattices = [
            ("exact", "binaural.hrirLattice.exact"),
            ("fine", "binaural.hrirLattice.fine"),
            ("balanced", "binaural.hrirLattice.balanced"),
            ("coarse", "binaural.hrirLattice.coarse"),
        ];
        let mut chosen = lattice.clone();
        widgets::label_row_help(
            ui,
            t("binaural.hrirUpdateLatticeLabel"),
            "help.hrirUpdateLattice",
            |ui| {
                widgets::bounded_combo(ui, 140.0, |ui, w| {
                    egui::ComboBox::from_id_salt("hrir-lattice")
                        .selected_text(t(lattices
                            .iter()
                            .find(|(id, _)| *id == lattice)
                            .map(|(_, key)| *key)
                            .unwrap_or("binaural.hrirLattice.balanced")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, key) in lattices {
                                ui.selectable_value(&mut chosen, id.to_owned(), t(key));
                            }
                        })
                });
            },
        );
        if chosen != lattice {
            self.set_option("hrir_update_lattice", serde_json::json!(chosen));
        }

        // The parametric sources carry their settings inside the source
        // string; the renderer echoes them in `hrirParams`, which
        // `ParametricHrtf::adopt` takes into the panel's.
        if source == "pinna" {
            let presets = [
                ("pbnh", "binaural.pinnaPreset.pbnh"),
                ("rd", "binaural.pinnaPreset.rd"),
            ];
            let current = self.profile_edits.hrtf.pinna_preset.clone();
            let mut chosen = current.clone();
            widgets::label_row_help(
                ui,
                t("binaural.pinnaPreset"),
                "help.binaural.pinnaPreset",
                |ui| {
                    widgets::bounded_combo(ui, 120.0, |ui, w| {
                        egui::ComboBox::from_id_salt("pinna-preset")
                            .selected_text(t(presets
                                .iter()
                                .find(|(id, _)| *id == current)
                                .map(|(_, key)| *key)
                                .unwrap_or("binaural.pinnaPreset.pbnh")))
                            .width(w)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for (id, key) in presets {
                                    ui.selectable_value(&mut chosen, id.to_owned(), t(key));
                                }
                            })
                    });
                },
            );
            let mut changed = chosen != current;
            self.profile_edits.hrtf.pinna_preset = chosen;
            let mut d_scale = self.profile_edits.hrtf.pinna_d_scale;
            changed |= widgets::value_slider_help(
                ui,
                t("binaural.pinnaDScale"),
                "help.binaural.pinnaDScale",
                &mut d_scale,
                50.0..=150.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.profile_edits.hrtf.pinna_d_scale = d_scale;
            let mut depth = self.profile_edits.hrtf.pinna_depth;
            changed |= widgets::value_slider_help(
                ui,
                t("binaural.pinnaDepth"),
                "help.binaural.pinnaDepth",
                &mut depth,
                0.0..=100.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.profile_edits.hrtf.pinna_depth = depth;
            if changed {
                self.send_hrir_source("pinna");
            }
        } else if source == "prtf" {
            let mut depth = self.profile_edits.hrtf.prtf_depth;
            let mut changed = widgets::value_slider_help(
                ui,
                t("binaural.prtfDepth"),
                "help.binaural.prtfDepth",
                &mut depth,
                0.0..=100.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.profile_edits.hrtf.prtf_depth = depth;
            let mut freq_scale = self.profile_edits.hrtf.prtf_freq_scale;
            changed |= widgets::value_slider_help(
                ui,
                t("binaural.prtfFreqScale"),
                "help.binaural.prtfFreqScale",
                &mut freq_scale,
                50.0..=150.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.profile_edits.hrtf.prtf_freq_scale = freq_scale;
            if changed {
                self.send_hrir_source("prtf");
            }
        }
    }

    /// The BRIR source's inset: the file, what the renderer holds of it (or
    /// why it holds nothing), and the load options.
    fn brir_rows(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>) {
        let small = |line: String, color: egui::Color32| {
            RichText::new(line)
                .size(theme::FONT_SIZE_SMALL)
                .color(color)
        };
        let path = text(doc, &["brirSofaPath"]);
        match &path {
            Some(path) => {
                let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned();
                ui.label(small(format!("File: {name}"), theme::TEXT_MUTED))
                    .on_hover_text(path);
            }
            None => {
                ui.label(small(t("binaural.brirNoFile").to_owned(), theme::WARN));
            }
        }
        let status = doc.and_then(|d| d.get("brir"));
        let loaded = status
            .and_then(|b| b.get("loaded"))
            .filter(|v| !v.is_null());
        if let Some(error) = text(doc, &["brir", "error"]) {
            ui.label(small(t("binaural.brirError").to_owned(), theme::WARN))
                .on_hover_text(error);
        } else if let Some(loaded) = loaded {
            let count = |key: &str| loaded.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
            let conventions = loaded
                .get("conventions")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("BRIR")
                .to_owned();
            let (taps, rate) = (count("maxTaps"), count("sampleRate"));
            let seconds = if rate > 0 {
                taps as f64 / rate as f64
            } else {
                0.0
            };
            let line = tf(
                "binaural.brirLoaded",
                &[
                    ("conventions", conventions.as_str()),
                    ("emitters", &count("emitters").to_string()),
                    ("orientations", &count("orientations").to_string()),
                    ("seconds", &format!("{seconds:.2}")),
                    (
                        "mb",
                        &format!("{:.0}", count("bytes") as f64 / (1024.0 * 1024.0)),
                    ),
                ],
            );
            ui.label(small(line, theme::TEXT_MUTED));
        } else if path.is_some() {
            ui.label(small(
                t("binaural.brirLoading").to_owned(),
                theme::TEXT_MUTED,
            ));
        }
        // The set's loudspeakers did not fit the speaker stage: the room
        // renders on the editable layout instead, and the view shows that.
        if let Some(error) = text(doc, &["brir", "layoutError"]) {
            ui.label(small(t("binaural.brirLayoutError").to_owned(), theme::WARN))
                .on_hover_text(error);
        }

        // Load options: a change reloads the set on the renderer.
        let tracking = match status.and_then(|b| b.get("headTracking")) {
            Some(serde_json::Value::Bool(true)) => "on",
            Some(serde_json::Value::Bool(false)) => "off",
            _ => "auto",
        };
        let mut chosen = tracking;
        widgets::label_row_help(
            ui,
            t("binaural.brirHeadTracking"),
            "help.binaural.brirHeadTracking",
            |ui| {
                widgets::bounded_combo(ui, 160.0, |ui, w| {
                    egui::ComboBox::from_id_salt("brir-head-tracking")
                        .selected_text(t(BRIR_TRACKING
                            .iter()
                            .find(|(id, _)| *id == tracking)
                            .map(|(_, key)| *key)
                            .unwrap_or("binaural.brirHeadTracking.auto")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, key) in BRIR_TRACKING {
                                ui.selectable_value(&mut chosen, *id, t(key));
                            }
                        })
                });
            },
        );
        if chosen != tracking {
            cmd::control_brir_head_tracking(
                &self.host,
                match chosen {
                    "on" => Some(true),
                    "off" => Some(false),
                    _ => None,
                },
            );
        }
        let mut max_length = number(doc, &["brir", "maxLengthS"], 2.0) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.brirMaxLength"),
            "help.binaural.brirMaxLength",
            &mut max_length,
            0.0..=5.0,
            0.1,
            |v| {
                if v <= 0.0 {
                    t("binaural.brirWhole").to_owned()
                } else {
                    format!("{v:.1} s")
                }
            },
        ) {
            cmd::control_brir_max_length(&self.host, max_length);
        }
        let mut floor = number(doc, &["brir", "tailFloorDb"], 60.0) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.brirTailFloor"),
            "help.binaural.brirTailFloor",
            &mut floor,
            30.0..=90.0,
            1.0,
            |v| format!("{v:.0} dB"),
        ) {
            cmd::control_brir_tail_floor(&self.host, floor);
        }
        // The registry carries the optimistic value until the echo.
        let mut room =
            self.host
                .read()
                .option_f64("brir_room_level_db")
                .unwrap_or_else(|| number(doc, &["brir", "roomLevelDb"], 0.0)) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.brirRoomLevel"),
            "help.binaural.brirRoomLevel",
            &mut room,
            -30.0..=6.0,
            0.5,
            |v| format!("{v:+.1} dB"),
        ) {
            cmd::control_brir_room_level(&self.host, room);
        }
    }

    fn send_hrir_source(&mut self, source: &str) {
        send_source(&self.host, &self.profile_edits, source);
    }

    fn distance_block(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>, path: BinauralPath) {
        Group::new(t("binaural.distanceTitle")).show(ui, |ui| self.distance_rows(ui, doc, path));
    }

    fn distance_rows(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>, path: BinauralPath) {
        // How a position is read is the direct path's question: the virtual
        // room pans through the speaker stage and keeps the room model.
        if path == BinauralPath::Direct {
            let mut sphere = flag(doc, &["sphereCoordinates"], false);
            if widgets::switch_row_help(
                ui,
                t("binaural.sphereCoordinates"),
                "help.binaural.sphereCoordinates",
                &mut sphere,
            ) {
                cmd::control_binaural_sphere_coordinates(&self.host, sphere);
            }
        }
        let mut scale = number(doc, &["unitScaleM"], 1.0) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.distanceScale"),
            "help.binaural.distanceScale",
            &mut scale,
            0.1..=10.0,
            0.1,
            |v| format!("{v:.1}"),
        ) {
            cmd::control_binaural_unit_scale(&self.host, scale);
        }
        let mut air = flag(doc, &["airAbsorption"], true);
        if widgets::switch_row_help(
            ui,
            t("binaural.airAbsorption"),
            "help.binaural.airAbsorption",
            &mut air,
        ) {
            cmd::control_binaural_air_absorption(&self.host, i32::from(air));
        }
    }

    fn room_block(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>) {
        Group::new(t("binaural.roomTitle")).show(ui, |ui| self.room_rows(ui, doc));
    }

    /// Early reflections and their parameters while they are on, then the
    /// late reverb and its own.
    fn room_rows(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>) {
        let mut reflections = flag(doc, &["reflections", "enabled"], false);
        if widgets::switch_row_help(
            ui,
            t("binaural.earlyReflections"),
            "help.binaural.earlyReflections",
            &mut reflections,
        ) {
            cmd::control_binaural_reflections_enabled(&self.host, i32::from(reflections));
        }
        if reflections {
            let mut level = number(doc, &["reflections", "level"], 0.5) as f32;
            if widgets::value_slider_help(
                ui,
                t("binaural.reflectionLevel"),
                "help.binaural.reflectionLevel",
                &mut level,
                0.0..=1.0,
                0.01,
                |v| format!("{v:.2}"),
            ) {
                cmd::control_binaural_reflections_level(&self.host, level);
            }
            let room = doc
                .and_then(|d| d.get("reflections"))
                .and_then(|r| r.get("roomM"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    let get = |i: usize, fallback: f64| {
                        a.get(i).and_then(|v| v.as_f64()).unwrap_or(fallback)
                    };
                    [get(0, 4.0), get(1, 5.0), get(2, 2.7)]
                })
                .unwrap_or([4.0, 5.0, 2.7]);
            for (index, (axis, label)) in [("width", "W"), ("depth", "D"), ("height", "H")]
                .into_iter()
                .enumerate()
            {
                let mut value = room[index] as f32;
                // One help for the three sliders, as the web has one label for
                // them; each slider opens its own card, under itself.
                let help = widgets::Help::text(
                    ("binaural-room", axis),
                    crate::i18n::lookup("help.binaural.room").unwrap_or(""),
                );
                if widgets::value_slider_help(
                    ui,
                    &format!("{} {label}", t("binaural.roomDims")),
                    help,
                    &mut value,
                    1.0..=20.0,
                    0.1,
                    |v| format!("{v:.1}"),
                ) {
                    cmd::control_binaural_reflections_room(&self.host, axis.to_owned(), value);
                }
            }
            // The room in use: the configured one grown to hold the scene
            // (`roomEffectiveM`), said when it differs, since the sliders
            // above are then a minimum rather than the room.
            if let Some(in_use) = doc
                .and_then(|d| d.get("reflections"))
                .and_then(|r| r.get("roomEffectiveM"))
                .and_then(|v| v.as_array())
                .filter(|a| a.len() == 3)
            {
                let value = |i: usize| in_use[i].as_f64().unwrap_or(room[i]);
                let grown = (0..3).any(|i| (value(i) - room[i]).abs() > 0.05);
                if grown {
                    ui.label(
                        RichText::new(tf(
                            "binaural.roomInUse",
                            &[
                                ("w", &format!("{:.1}", value(0))),
                                ("d", &format!("{:.1}", value(1))),
                                ("h", &format!("{:.1}", value(2))),
                            ],
                        ))
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::TEXT_MUTED),
                    );
                }
            }
            // The cutoff travels in hertz; the slider is in kilohertz.
            let mut cutoff_khz =
                (number(doc, &["reflections", "wallCutoffHz"], 6000.0) / 1000.0) as f32;
            if widgets::value_slider_help(
                ui,
                t("binaural.wallDamping"),
                "help.binaural.wallDamping",
                &mut cutoff_khz,
                1.0..=20.0,
                0.5,
                |v| format!("{v:.1}"),
            ) {
                cmd::control_binaural_reflections_wall_cutoff(&self.host, cutoff_khz * 1000.0);
            }
        }

        ui.separator();
        let mut reverb = flag(doc, &["reverb", "enabled"], false);
        if widgets::switch_row_help(
            ui,
            t("binaural.lateReverb"),
            "help.binaural.lateReverb",
            &mut reverb,
        ) {
            cmd::control_binaural_reverb_enabled(&self.host, i32::from(reverb));
        }
        if !reverb {
            return;
        }
        let mut level = number(doc, &["reverb", "level"], 0.25) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.reverbLevel"),
            "help.binaural.reverbLevel",
            &mut level,
            0.0..=1.0,
            0.01,
            |v| format!("{v:.2}"),
        ) {
            cmd::control_binaural_reverb_level(&self.host, level);
        }
        let mut rt60 = number(doc, &["reverb", "rt60S"], 0.35) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.rt60"),
            "help.binaural.rt60",
            &mut rt60,
            0.1..=1.5,
            0.05,
            |v| format!("{v:.2}"),
        ) {
            cmd::control_binaural_reverb_rt60(&self.host, rt60);
        }
        let mut size = number(doc, &["reverb", "size"], 1.0) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.reverbSize"),
            "help.binaural.reverbSize",
            &mut size,
            0.5..=2.0,
            0.05,
            |v| format!("{v:.2}"),
        ) {
            cmd::control_binaural_reverb_size(&self.host, size);
        }
        // The decay ratios are edited in octaves so unity sits mid-slider.
        self.decay_ratio_row(
            ui,
            t("binaural.reverbBassDecay"),
            "help.binaural.reverbBassDecay",
            cmd::control_binaural_reverb_rt60_low_ratio,
            number(doc, &["reverb", "rt60LowRatio"], 1.0),
        );
        self.decay_ratio_row(
            ui,
            t("binaural.reverbTrebleDecay"),
            "help.binaural.reverbTrebleDecay",
            cmd::control_binaural_reverb_rt60_high_ratio,
            number(doc, &["reverb", "rt60HighRatio"], 1.0),
        );
    }

    /// A ratio slider whose scale is log2, so 1.0 is the centre. `send` is the
    /// command the new ratio goes to, one per band.
    fn decay_ratio_row(
        &mut self,
        ui: &mut Ui,
        label: &str,
        help: &str,
        send: fn(&SharedState, f32),
        ratio: f64,
    ) {
        let mut octaves = if ratio > 0.0 {
            ratio.log2() as f32
        } else {
            0.0
        };
        if widgets::value_slider_help(ui, label, help, &mut octaves, -2.0..=2.0, 0.1, |v| {
            format!("{:.2}", 2f32.powf(v))
        }) {
            send(&self.host, 2f32.powf(octaves));
        }
    }

    /// The LFE's level over a main channel's bass, in dB (the registry option
    /// `binaural_lfe_gain_db`, +10 by default). Drawn only for a renderer that
    /// declares it.
    fn lfe_block(&mut self, ui: &mut Ui) {
        const KEY: &str = "binaural_lfe_gain_db";
        let mut db = {
            let live = self.host.read();
            if !live.declares_option(KEY) {
                return;
            }
            live.option_f64(KEY).unwrap_or(10.0) as f32
        };
        let changed = Group::new(t("binaural.lfeTitle"))
            .help("help.binaural.lfeGain")
            .show(ui, |ui| {
                widgets::value_slider_help(
                    ui,
                    t("binaural.lfeGain"),
                    "help.binaural.lfeGain",
                    &mut db,
                    -20.0..=15.0,
                    0.5,
                    |v| format!("{v:+.1} dB"),
                )
            });
        if changed {
            self.set_option(KEY, serde_json::json!(db));
        }
    }

    fn tracking_block(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>) {
        let step = number(doc, &["tracking", "calibrationStep"], 0.0) as usize;
        let (mut calibrate, mut recenter) = (false, false);
        Group::new(t("binaural.headTrackingTitle"))
            .help("help.binaural.headTracking")
            .actions(|ui| {
                calibrate = ui
                    .button(t("binaural.calibrateAxes"))
                    .on_hover_text(t("help.binaural.calibrateAxes"))
                    .clicked();
                recenter = ui.button(t("binaural.recenter")).clicked();
            })
            .show(ui, |ui| self.tracking_rows(ui, doc, step));
        if calibrate {
            let axis = CALIBRATION_STEPS.get(step).copied().unwrap_or("front");
            cmd::control_head_calibrate(&self.host, axis.to_owned());
        }
        if recenter {
            cmd::control_head_recenter(&self.host);
        }
    }

    fn tracking_rows(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>, step: usize) {
        let calibrated = flag(doc, &["tracking", "axesCalibrated"], false);
        // Where the calibration is up to, in the user's terms.
        if calibrated {
            widgets::note(ui, t("binaural.calibrateDone"));
        } else if step == 1 {
            ui.label(
                RichText::new(t("binaural.calibratePromptLeft"))
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::WARN),
            );
        } else if step == 2 {
            ui.label(
                RichText::new(t("binaural.calibratePromptUp"))
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::WARN),
            );
        }

        let source = TrackingSource::from_state(doc);
        let shown = match source {
            Ok(source) => t(source.i18n_key()).to_owned(),
            // A newer engine's source: its code, until one is chosen here.
            Err(code) => code.to_owned(),
        };
        let mut chosen_source = None;
        widgets::label_row_help(
            ui,
            t("binaural.trackSourceLabel"),
            "help.binaural.trackSource",
            |ui| {
                widgets::bounded_combo(ui, 170.0, |ui, w| {
                    egui::ComboBox::from_id_salt("track-source")
                        .selected_text(shown)
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for option in TrackingSource::ALL {
                                ui.add_enabled_ui(option.offered_by(doc), |ui| {
                                    let replaces = option.replaces(source);
                                    if ui
                                        .selectable_label(!replaces, t(option.i18n_key()))
                                        .clicked()
                                        && replaces
                                    {
                                        chosen_source = Some(option);
                                    }
                                });
                            }
                        })
                });
            },
        );
        if let Some(chosen) = chosen_source {
            cmd::control_head_tracking_source(&self.host, chosen);
        }

        // The rows the source reads, in the place of one another so the rows
        // below move as little as possible: the OSC address and format (two
        // rows), or the helper's status (two lines) and the Sony app's port.
        // The engine keeps the OSC settings while a helper source is chosen.
        // A source this build does not know shows the helper's status alone.
        let helper_help = match source {
            Ok(source) => source.helper_help_key(),
            Err(_) => Some("help.binaural.trackSource"),
        };
        match helper_help {
            None => self.tracking_osc_rows(ui, doc),
            Some(help) => {
                tracker_status(ui, &HelperStatus::from_state(doc), help);
                if source == Ok(TrackingSource::Sony) {
                    let port = sony_port(doc).to_string();
                    let typed = widgets::label_row_help(
                        ui,
                        t("binaural.trackSonyPortLabel"),
                        "help.binaural.trackSonyPort",
                        |ui| {
                            self.tracker_port_edit.show(
                                ui,
                                self.profile_edits.context(),
                                "tracker-sony-port",
                                &port,
                                &DEFAULT_SONY_PORT.to_string(),
                                64.0,
                                false,
                            )
                        },
                    );
                    if let Some(typed) = typed {
                        // A value that is not a port is not sent; the field
                        // then shows the engine's port again.
                        typed.commit(&self.host, |typed| {
                            cmd::control_head_tracking_sony_port(&self.host, &typed)
                        });
                    }
                }
            }
        }

        let mut smoothing = number(doc, &["tracking", "smoothing"], 0.2) as f32;
        if widgets::value_slider_help(
            ui,
            t("binaural.trackSmoothing"),
            "help.binaural.trackSmoothing",
            &mut smoothing,
            0.0..=0.99,
            0.01,
            |v| format!("{v:.2}"),
        ) {
            cmd::control_head_tracking_smoothing(&self.host, smoothing);
        }
        let mut invert = flag(doc, &["tracking", "invert"], false);
        if widgets::switch_row_help(
            ui,
            t("binaural.invertRotation"),
            "help.binaural.invertRotation",
            &mut invert,
        ) {
            cmd::control_head_tracking_invert(&self.host, i32::from(invert));
        }

        // The live pose, as the tracker reports it.
        let pose = self.host.read().head_pose;
        if let Some([w, x, y, z]) = pose {
            let (yaw, pitch, roll) = euler_degrees(w, x, y, z);
            ui.horizontal(|ui| {
                crate::ui::help::label(ui, t("binaural.pose"), "help.binaural.pose");
                ui.label(
                    RichText::new(format!("yaw {yaw:.0}°  pitch {pitch:.0}°  roll {roll:.0}°"))
                        .monospace()
                        .size(theme::FONT_SIZE_SMALL)
                        .color(theme::TEXT_MUTED),
                );
            });
            crate::ui::help::card(ui, "help.binaural.pose");
        }
    }

    /// The OSC source's rows: the address the orientation arrives on and how
    /// it is encoded.
    fn tracking_osc_rows(&mut self, ui: &mut Ui, doc: Option<&serde_json::Value>) {
        let address = text(doc, &["tracking", "address"]).unwrap_or_default();
        let edited = widgets::label_row_help(
            ui,
            t("binaural.oscAddressLabel"),
            "help.binaural.oscAddress",
            |ui| {
                self.head_address_edit.show(
                    ui,
                    self.profile_edits.context(),
                    "tracking-address",
                    &address,
                    "/android/rotationvector",
                    170.0,
                    true,
                )
            },
        );
        if let Some(address) = edited {
            address.commit(&self.host, |address| {
                cmd::control_head_tracking_address(&self.host, address)
            });
        }

        let format = text(doc, &["tracking", "format"]).unwrap_or_else(|| "auto".to_owned());
        let mut chosen = format.clone();
        widgets::label_row_help(
            ui,
            t("binaural.trackFormatLabel"),
            "help.binaural.trackFormat",
            |ui| {
                widgets::bounded_combo(ui, 140.0, |ui, w| {
                    egui::ComboBox::from_id_salt("track-format")
                        .selected_text(t(TRACK_FORMATS
                            .iter()
                            .find(|(id, _)| *id == format)
                            .map(|(_, key)| *key)
                            .unwrap_or("common.auto")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, key) in TRACK_FORMATS {
                                ui.selectable_value(&mut chosen, (*id).to_owned(), t(key));
                            }
                        })
                });
            },
        );
        if chosen != format {
            cmd::control_head_tracking_format(&self.host, chosen.clone());
        }
    }
}

/// The tracker helper's status, in two lines that keep their height
/// whatever they hold: the state with its dot, opening `help`, and under it
/// the device, its battery and the engine's message, cut to one line (the
/// whole on hover) and kept blank when there is nothing to say.
fn tracker_status(ui: &mut Ui, status: &HelperStatus, help: &str) {
    let state = match status.state.i18n_key() {
        Some(key) => t(key).to_owned(),
        None => status.code.clone(),
    };
    let colour = match status.state {
        HelperState::Receiving => theme::OK,
        HelperState::Starting
        | HelperState::Scanning
        | HelperState::Connecting
        | HelperState::Waiting => theme::ACCENT,
        HelperState::Stale => theme::WARN,
        HelperState::Missing | HelperState::Error => theme::ERROR,
        HelperState::Off | HelperState::Unknown => theme::TEXT_DIM,
    };
    widgets::label_row_help(ui, t("binaural.trackerStatusLabel"), help, |ui| {
        // Right to left: the text at the edge, its dot before it.
        ui.add(egui::Label::new(state).truncate());
        let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.0, colour);
    });

    let battery = status.battery.map(|percent| {
        tf(
            "binaural.trackerBattery",
            &[("percent", &percent.to_string())],
        )
    });
    let detail = [
        status.device.as_deref(),
        battery.as_deref(),
        status.message.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let detail_colour = if status.state.is_problem() && status.message.is_some() {
        theme::WARN
    } else {
        theme::TEXT_MUTED
    };
    // A space holds the line's height while it is empty.
    let line = if detail.is_empty() {
        " ".to_owned()
    } else {
        detail
    };
    ui.add(
        egui::Label::new(
            RichText::new(line)
                .size(theme::FONT_SIZE_SMALL)
                .color(detail_colour),
        )
        .truncate(),
    );
}

/// The readout's angles, from the tracker's quaternion.
fn euler_degrees(w: f32, x: f32, y: f32, z: f32) -> (f32, f32, f32) {
    let yaw = (2.0 * (w * z + x * y)).atan2(1.0 - 2.0 * (y * y + z * z));
    let pitch = (2.0 * (w * x - z * y)).clamp(-1.0, 1.0).asin();
    let roll = (2.0 * (w * y + z * x)).atan2(1.0 - 2.0 * (x * x + y * y));
    (yaw.to_degrees(), pitch.to_degrees(), roll.to_degrees())
}

#[cfg(test)]
mod tests {
    use super::send_source;

    /// B plays a source without settings and reports none: picking a parametric
    /// one there sent it the settings of A.
    #[test]
    fn parametric_settings_stay_in_their_profile() {
        use crate::osc::{dispatch, parser::OscEvent};
        use crate::ui::profile_edits::{ProfileEdits, test_host};
        let (host, live, _rx) = test_host::new();
        let reports = |params: &str| {
            let value = format!(r#"{{"binaural":{{"hrirSource":"x","hrirParams":{params}}}}}"#);
            dispatch::apply_event(&mut live.lock().unwrap(), OscEvent::StateRenderer { value });
        };
        let ctx = egui::Context::default();
        let frame = |edits: &mut ProfileEdits| {
            edits.follow(&host, &ctx);
            let doc = host.read().app.binaural.clone();
            edits.hrtf.adopt(doc.as_ref());
            edits.hrtf.source("pinna")
        };
        let of_a = r#"{"preset":"rd","dScalePct":80,"depthPct":40}"#;
        test_host::announce(&live, "A");
        reports(of_a);
        let mut edits = ProfileEdits::new(&host);
        assert_eq!(frame(&mut edits), "pinna:rd:80:40");
        reports("null");
        assert_eq!(frame(&mut edits), "pinna:rd:80:40", "kept within A");
        reports(of_a);

        // Between the announcement and B's state, and after it.
        test_host::announce(&live, "B");
        assert_eq!(frame(&mut edits), "pinna:pbnh:100:100");
        reports("null");
        assert_eq!(frame(&mut edits), "pinna:pbnh:100:100");

        // A profile with the same settings as the last does show them.
        test_host::announce(&live, "A");
        reports(of_a);
        assert_eq!(frame(&mut edits), "pinna:rd:80:40");
        test_host::announce(&live, "B");
        reports(of_a);
        assert_eq!(frame(&mut edits), "pinna:rd:80:40");
    }

    /// The source is picked in a frame drawn for A; B is announced before the
    /// pick is sent.
    #[test]
    fn a_parametric_source_is_sent_to_the_profile_its_settings_are_of() {
        use crate::ui::profile_edits::{ProfileEdits, test_host};
        let (host, live, rx) = test_host::new();
        test_host::announce(&live, "A");
        let mut edits = ProfileEdits::new(&host);
        let doc = serde_json::json!({ "hrirParams": { "freqScalePct": 90, "depthPct": 30 } });
        edits.hrtf.adopt(Some(&doc));
        send_source(&host, &edits, "prtf");
        let sent = test_host::sent(&rx);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("prtf:90:30"), "{sent:?}");

        test_host::announce(&live, "B");
        send_source(&host, &edits, "prtf");
        assert!(test_host::sent(&rx).is_empty());
    }
}
