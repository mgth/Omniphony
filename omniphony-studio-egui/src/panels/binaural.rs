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
use crate::ui::text_draft::TextDraft;
use crate::ui::{theme, widgets};

/// Which measured head orientations of a BRIR stay resident, as the
/// renderer reports it (`auto` follows whether head tracking is in use).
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
        self.adopt_hrir_params(doc);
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
        if path != BinauralPath::Brir {
            self.distance_block(ui, doc, path);
            self.room_block(ui, doc);
        }
        self.tracking_block(ui, doc);
    }

    /// Take the parametric settings the renderer echoes (`hrirParams`) when
    /// they change: at connect, after a profile switch or a reload. Without
    /// it the sliders showed their defaults over a saved setup, and touching
    /// one sent the defaults of the others. During a drag the echo is what
    /// was just sent, so nothing fights the slider.
    fn adopt_hrir_params(&mut self, doc: Option<&serde_json::Value>) {
        let Some(params) = doc
            .and_then(|d| d.get("hrirParams"))
            .filter(|p| p.is_object())
        else {
            return;
        };
        // Seen under the session and profile shown: the same parameters
        // reported by another profile are that profile's, and replace what
        // was chosen for the one before (sent or not).
        let same_owner = self
            .hrir_params_owner
            .as_ref()
            .is_some_and(|owner| owner.is_current(&self.host));
        if same_owner && self.hrir_params_seen.as_ref() == Some(params) {
            return;
        }
        self.hrir_params_seen = Some(params.clone());
        self.hrir_params_owner = Some(crate::host::commands::layout_io::DraftContext::of(
            &self.host,
        ));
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

    /// The Essentials view's HRTF group: the source, its file and what was
    /// loaded, without the rows that shape it.
    pub(crate) fn essentials_hrtf(&mut self, ui: &mut Ui) {
        let doc = {
            let live = self.host.read();
            live.app.binaural.clone()
        };
        let doc = doc.as_ref();
        self.adopt_hrir_params(doc);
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
        // A room response is chosen as a path of this machine.
        let local = crate::host::commands::app::renderer_is_local(&self.host);
        let can_pick = self.frame_picker_opens(true);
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
                    let button = ui
                        .add_enabled(can_pick, egui::Button::new(t("backend.file.browse")))
                        .on_hover_text(t("binaural.brirBrowseTitle"));
                    browse_brir = if local {
                        button
                    } else {
                        button.on_disabled_hover_text(t("files.pickRemote"))
                    }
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
        let mut eq = flag(doc, &["diffuseFieldEq"], false);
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
        // `adopt_hrir_params` takes into these fields.
        if source == "pinna" {
            let presets = [
                ("pbnh", "binaural.pinnaPreset.pbnh"),
                ("rd", "binaural.pinnaPreset.rd"),
            ];
            let current = self.pinna_preset.clone();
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
            self.pinna_preset = chosen;
            let mut d_scale = self.pinna_d_scale;
            changed |= widgets::value_slider_help(
                ui,
                t("binaural.pinnaDScale"),
                "help.binaural.pinnaDScale",
                &mut d_scale,
                50.0..=150.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.pinna_d_scale = d_scale;
            let mut depth = self.pinna_depth;
            changed |= widgets::value_slider_help(
                ui,
                t("binaural.pinnaDepth"),
                "help.binaural.pinnaDepth",
                &mut depth,
                0.0..=100.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.pinna_depth = depth;
            if changed {
                self.send_hrir_source("pinna");
            }
        } else if source == "prtf" {
            let mut depth = self.prtf_depth;
            let mut changed = widgets::value_slider_help(
                ui,
                t("binaural.prtfDepth"),
                "help.binaural.prtfDepth",
                &mut depth,
                0.0..=100.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.prtf_depth = depth;
            let mut freq_scale = self.prtf_freq_scale;
            changed |= widgets::value_slider_help(
                ui,
                t("binaural.prtfFreqScale"),
                "help.binaural.prtfFreqScale",
                &mut freq_scale,
                50.0..=150.0,
                5.0,
                |v| format!("{v:.0}"),
            );
            self.prtf_freq_scale = freq_scale;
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
            self.commit_draft(|host| {
                cmd::control_brir_head_tracking(
                    host,
                    match chosen {
                        "on" => Some(true),
                        "off" => Some(false),
                        _ => None,
                    },
                )
            });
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
    }

    /// The parametric sources encode their parameters in the source string.
    fn send_hrir_source(&mut self, source: &str) {
        let value = match source {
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
        };
        if !self.commit_draft(|host| cmd::control_hrir_source(host, value)) {
            // Refused: the parameters shown go back to the renderer's, also
            // when it reports the very ones it reported before, so the
            // choice that was not sent is not sent with the next edit.
            self.hrir_params_seen = None;
        }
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
        let mut chosen_source = source;
        widgets::label_row_help(
            ui,
            t("binaural.trackSourceLabel"),
            "help.binaural.trackSource",
            |ui| {
                widgets::bounded_combo(ui, 170.0, |ui, w| {
                    egui::ComboBox::from_id_salt("track-source")
                        .selected_text(t(source.i18n_key()))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for option in TrackingSource::ALL {
                                ui.add_enabled_ui(option.offered_by(doc), |ui| {
                                    ui.selectable_value(
                                        &mut chosen_source,
                                        option,
                                        t(option.i18n_key()),
                                    );
                                });
                            }
                        })
                });
            },
        );
        if chosen_source != source {
            // A choice made over the source shown: only for the session and
            // profile it was made under, like the panel's other option menus.
            self.commit_draft(|host| cmd::control_head_tracking_source(host, chosen_source));
        }

        // Typed where it can be committed: not while a connection is being
        // made (what `commit_draft` would refuse).
        let settled = crate::host::commands::layout_io::DraftContext::fields_settled(&self.host);
        let edits = tracking_source_rows(
            ui,
            source,
            doc,
            settled,
            TrackingFields {
                address: &mut self.head_address_edit,
                port: &mut self.tracker_port_edit,
                shown: &mut self.tracking_rows_source,
            },
        );
        for edit in edits {
            match edit {
                // Text is only for the session and profile it was typed under,
                // like every other draft.
                TrackingEdit::Address(address) => {
                    self.commit_draft(|host| cmd::control_head_tracking_address(host, address));
                }
                TrackingEdit::SonyPort(typed) => {
                    // A value that is not a port is not sent; the field then
                    // shows the engine's port again.
                    self.commit_draft(|host| {
                        let _ = cmd::control_head_tracking_sony_port(host, &typed);
                    });
                }
                TrackingEdit::Format(format) => {
                    self.commit_draft(|host| cmd::control_head_tracking_format(host, format));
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
}

/// One thing the head-tracking source's rows asked for in a frame.
#[derive(Debug, PartialEq, Eq)]
enum TrackingEdit {
    /// The OSC address typed and committed (Enter or blur).
    Address(String),
    /// The OSC format chosen.
    Format(String),
    /// The Sony app's port typed and committed, as typed.
    SonyPort(String),
}

/// The text fields of the tracking source's rows, and the source they were
/// last drawn for.
struct TrackingFields<'a> {
    address: &'a mut TextDraft,
    port: &'a mut TextDraft,
    shown: &'a mut Option<TrackingSource>,
}

/// The rows the source reads, in the place of one another so the rows below
/// move as little as possible: the OSC address and format (two rows), or the
/// helper's status (two lines) and the Sony app's port. The engine keeps the
/// OSC settings while a helper source is chosen.
///
/// Text is typed for the source shown: when another source is shown (chosen
/// here, by another client or by a profile), what was typed in a field of
/// the one before is dropped, with its edit history, and never committed
/// once that source is shown again. The fields are disabled while
/// `settled` is false: text typed then could not be committed.
fn tracking_source_rows(
    ui: &mut Ui,
    source: TrackingSource,
    doc: Option<&serde_json::Value>,
    settled: bool,
    fields: TrackingFields<'_>,
) -> Vec<TrackingEdit> {
    // Empty in almost every frame: no allocation then.
    let mut edits = Vec::new();
    if *fields.shown != Some(source) {
        fields.address.discard();
        fields.port.discard();
        *fields.shown = Some(source);
    }
    let Some(help) = source.helper_help_key() else {
        let address = text(doc, &["tracking", "address"]).unwrap_or_default();
        let edited = widgets::label_row_help(
            ui,
            t("binaural.oscAddressLabel"),
            "help.binaural.oscAddress",
            |ui| {
                ui.add_enabled_ui(settled, |ui| {
                    fields.address.show(
                        ui,
                        "tracking-address",
                        &address,
                        "/android/rotationvector",
                        170.0,
                        true,
                    )
                })
                .inner
            },
        );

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
        edits.extend(edited.map(TrackingEdit::Address));
        if chosen != format {
            edits.push(TrackingEdit::Format(chosen));
        }
        return edits;
    };

    tracker_status(ui, &HelperStatus::from_state(doc), help);
    if source != TrackingSource::Sony {
        return edits;
    }
    let port = sony_port(doc).to_string();
    let typed = widgets::label_row_help(
        ui,
        t("binaural.trackSonyPortLabel"),
        "help.binaural.trackSonyPort",
        |ui| {
            ui.add_enabled_ui(settled, |ui| {
                fields.port.show(
                    ui,
                    "tracker-sony-port",
                    &port,
                    &DEFAULT_SONY_PORT.to_string(),
                    64.0,
                    false,
                )
            })
            .inner
        },
    );
    edits.extend(typed.map(TrackingEdit::SonyPort));
    edits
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

/// The readout's angles, from the rendered quaternion: the inverse of the
/// renderer's `HeadPose::from_euler_deg`, which composes yaw about Z, then
/// pitch about X, then roll about Y (q = qz·qx·qy).
///
/// Looking straight up or down (pitch ±90°), yaw and roll turn about the
/// same axis and only their sum (up) or difference (down) is defined: the
/// readout then puts all of it in yaw and shows roll 0.
fn euler_degrees(w: f32, x: f32, y: f32, z: f32) -> (f32, f32, f32) {
    // The rotation matrix entries the angles come from (R = Rz·Rx·Ry).
    let r12 = 2.0 * (x * y - w * z);
    let r22 = 1.0 - 2.0 * (x * x + z * z);
    let r32 = 2.0 * (y * z + w * x);
    let r31 = 2.0 * (x * z - w * y);
    let r33 = 1.0 - 2.0 * (x * x + y * y);
    // |cos pitch|, from the column that carries it.
    let cos_pitch = r12.hypot(r22);
    let pitch = r32.atan2(cos_pitch);
    let (yaw, roll) = if cos_pitch > 1e-3 {
        ((-r12).atan2(r22), (-r31).atan2(r33))
    } else {
        let r11 = 1.0 - 2.0 * (y * y + z * z);
        let r21 = 2.0 * (x * y + w * z);
        (r21.atan2(r11), 0.0)
    };
    (yaw.to_degrees(), pitch.to_degrees(), roll.to_degrees())
}

#[cfg(test)]
mod tracking_rows_tests {
    use super::*;

    /// The tracking rows' fields, kept across frames as the app keeps them.
    #[derive(Default)]
    struct Fields {
        address: TextDraft,
        port: TextDraft,
        shown: Option<TrackingSource>,
    }

    struct Harness {
        ctx: egui::Context,
        fields: Fields,
        time: f64,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                ctx: egui::Context::default(),
                fields: Fields::default(),
                time: 0.0,
            }
        }

        /// One frame of the rows for `source`, a couple of seconds after the
        /// one before (egui keeps an undo point per pause in the typing).
        fn frame(
            &mut self,
            source: TrackingSource,
            settled: bool,
            events: Vec<egui::Event>,
        ) -> Vec<TrackingEdit> {
            self.passes(&[source], settled, events)
        }

        /// One frame drawn in as many passes as `sources` holds, the rows of
        /// `sources[n]` in pass `n`: the renderer's document is read anew in
        /// each pass, and egui runs another one when a widget asks for it.
        fn passes(
            &mut self,
            sources: &[TrackingSource],
            settled: bool,
            events: Vec<egui::Event>,
        ) -> Vec<TrackingEdit> {
            self.time += 2.0;
            let input = egui::RawInput {
                time: Some(self.time),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                events,
                ..Default::default()
            };
            let fields = &mut self.fields;
            let mut edits = Vec::new();
            let mut output = self.ctx.run_ui(input, |ui| {
                let pass = ui.ctx().current_pass_index();
                let source = sources[pass.min(sources.len() - 1)];
                if pass + 1 < sources.len() {
                    ui.ctx().request_discard("the test's next pass");
                }
                let doc = serde_json::json!({
                    "tracking": {
                        "source": source.as_str(),
                        "address": "/a",
                        "format": "auto",
                        "sonyPort": 4243,
                    },
                });
                edits.extend(tracking_source_rows(
                    ui,
                    source,
                    Some(&doc),
                    settled,
                    TrackingFields {
                        address: &mut fields.address,
                        port: &mut fields.port,
                        shown: &mut fields.shown,
                    },
                ));
            });
            output.textures_delta.clear();
            edits
        }

        /// Focus the field `draft` shows now, for the next frame.
        fn focus(&self, draft: fn(&Fields) -> &TextDraft) {
            let id = draft(&self.fields)
                .widgets()
                .next()
                .expect("the field was shown");
            self.ctx.memory_mut(|m| m.request_focus(id));
        }
    }

    fn port_field(f: &Fields) -> &TextDraft {
        &f.port
    }

    fn address_field(f: &Fields) -> &TextDraft {
        &f.address
    }

    /// The text field `source`'s rows show.
    fn field_of(source: TrackingSource) -> fn(&Fields) -> &TextDraft {
        if source == TrackingSource::Sony {
            port_field
        } else {
            address_field
        }
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }
    }

    fn undo() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }
    }

    fn typed(text: &str) -> egui::Event {
        egui::Event::Text(text.into())
    }

    /// Type `text` in the field `draft` shows, under `source`.
    fn type_in(
        h: &mut Harness,
        source: TrackingSource,
        draft: fn(&Fields) -> &TextDraft,
        text: &str,
    ) {
        h.focus(draft);
        assert!(h.frame(source, true, vec![]).is_empty());
        assert!(h.frame(source, true, vec![typed(text)]).is_empty());
        assert!(h.frame(source, true, vec![]).is_empty());
    }

    /// The control: what is typed under the source shown is committed.
    #[test]
    fn text_typed_for_the_source_shown_is_committed() {
        let mut h = Harness::new();
        h.frame(TrackingSource::Sony, true, vec![]);
        type_in(&mut h, TrackingSource::Sony, port_field, "5");
        assert_eq!(
            h.frame(TrackingSource::Sony, true, vec![key(egui::Key::Enter)]),
            [TrackingEdit::SonyPort("42435".into())]
        );

        let mut h = Harness::new();
        h.frame(TrackingSource::Osc, true, vec![]);
        type_in(&mut h, TrackingSource::Osc, address_field, "b");
        assert_eq!(
            h.frame(TrackingSource::Osc, true, vec![key(egui::Key::Enter)]),
            [TrackingEdit::Address("/ab".into())]
        );
    }

    /// Another source shown, for a single frame or a single pass of one,
    /// ends what was typed in the fields of the one before: neither Enter
    /// nor Undo then Enter, in the field shown again, commits it. (A field
    /// missing from a whole frame already loses its draft in `TextDraft`; a
    /// source shown in one pass only leaves no such gap.)
    #[test]
    fn a_draft_of_a_source_no_longer_shown_is_never_committed() {
        for (source, other, multi_pass) in [
            (TrackingSource::Sony, TrackingSource::Nx, false),
            (TrackingSource::Sony, TrackingSource::Osc, false),
            (TrackingSource::Osc, TrackingSource::Sony, false),
            (TrackingSource::Osc, TrackingSource::Nx, false),
            (TrackingSource::Sony, TrackingSource::Nx, true),
            (TrackingSource::Osc, TrackingSource::Sony, true),
        ] {
            let draft = field_of(source);
            let mut h = Harness::new();
            h.frame(source, true, vec![]);
            type_in(&mut h, source, draft, "9");
            if multi_pass {
                // The document changes between two passes of one frame:
                // the field is drawn in every frame, never missing one.
                assert!(h.passes(&[source, other], true, vec![]).is_empty());
            } else {
                // Another client, a profile or this panel's choice shows
                // another source for one frame, then this one again.
                assert!(h.frame(other, true, vec![]).is_empty());
            }
            assert!(h.frame(source, true, vec![]).is_empty());
            assert!(
                h.frame(source, true, vec![key(egui::Key::Enter)])
                    .is_empty(),
                "{source:?} → {other:?} (multi-pass {multi_pass}): Enter committed the old draft"
            );
            // Focused again, Enter alone: whatever egui says of the focus
            // the old widget lost, nothing typed before is left to commit.
            h.focus(draft);
            assert!(h.frame(source, true, vec![]).is_empty());
            assert!(
                h.frame(source, true, vec![key(egui::Key::Enter)])
                    .is_empty(),
                "{source:?} → {other:?} (multi-pass {multi_pass}): the refocused field committed the old draft"
            );
            h.focus(draft);
            assert!(h.frame(source, true, vec![]).is_empty());
            assert!(h.frame(source, true, vec![undo()]).is_empty());
            assert!(
                h.frame(source, true, vec![key(egui::Key::Enter)])
                    .is_empty(),
                "{source:?} → {other:?} (multi-pass {multi_pass}): Undo brought the old draft back"
            );
        }
    }

    /// While a commit would be refused the fields take no text, and what
    /// was typed before is not committed once they are enabled again.
    #[test]
    fn the_fields_take_no_text_while_a_commit_would_be_refused() {
        for source in [TrackingSource::Sony, TrackingSource::Osc] {
            let draft = field_of(source);
            let mut h = Harness::new();
            h.frame(source, true, vec![]);
            type_in(&mut h, source, draft, "7");
            assert!(h.frame(source, false, vec![typed("8")]).is_empty());
            assert!(
                h.frame(source, false, vec![key(egui::Key::Enter)])
                    .is_empty(),
                "{source:?}: a disabled field committed"
            );
            assert!(h.frame(source, true, vec![]).is_empty());
            assert!(
                h.frame(source, true, vec![key(egui::Key::Enter)])
                    .is_empty(),
                "{source:?}: text typed before the hold was committed after it"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::euler_degrees;

    /// `HeadPose::from_euler_deg` as the renderer builds it: qz·qx·qy.
    fn from_euler_deg(yaw: f32, pitch: f32, roll: f32) -> [f32; 4] {
        let mul = |a: [f32; 4], b: [f32; 4]| {
            [
                a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
                a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
                a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
                a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
            ]
        };
        let half = |deg: f32| (deg.to_radians() * 0.5).sin_cos();
        let (sy, cy) = half(yaw);
        let (sp, cp) = half(pitch);
        let (sr, cr) = half(roll);
        mul(
            mul([cy, 0.0, 0.0, sy], [cp, sp, 0.0, 0.0]),
            [cr, 0.0, sr, 0.0],
        )
    }

    /// Each angle reads back where it was set, mixed axes included, for
    /// either sign of the quaternion.
    #[test]
    fn the_readout_decodes_the_renderers_rotation_order() {
        for (yaw, pitch, roll) in [
            (90.0, 0.0, 0.0),
            (0.0, 30.0, 0.0),
            (0.0, 0.0, 30.0),
            (90.0, 30.0, 0.0),
            (45.0, 30.0, 20.0),
            (-120.0, -40.0, 75.0),
            (170.0, 10.0, -160.0),
        ] {
            let [w, x, y, z] = from_euler_deg(yaw, pitch, roll);
            for sign in [1.0, -1.0] {
                let (a, b, c) = euler_degrees(sign * w, sign * x, sign * y, sign * z);
                for (got, want) in [(a, yaw), (b, pitch), (c, roll)] {
                    assert!(
                        (got - want).abs() < 1e-3,
                        "{yaw}/{pitch}/{roll} read as {a}/{b}/{c}"
                    );
                }
            }
        }
    }

    /// The angles shown, composed again, give the orientation that was
    /// rendered: everywhere, the poles of pitch and their surroundings
    /// included, where yaw and roll are not each defined.
    #[test]
    fn the_readout_recomposes_the_rendered_orientation() {
        let normalized = |q: [f32; 4]| {
            let n = q.iter().map(|c| c * c).sum::<f32>().sqrt();
            q.map(|c| c / n)
        };
        let angle_deg = |a: [f32; 4], b: [f32; 4]| {
            let dot: f32 = a.iter().zip(b).map(|(p, q)| p * q).sum();
            (2.0 * dot.abs().min(1.0).acos()).to_degrees()
        };
        for pitch in [90.0, -90.0, 89.99, -89.99, 89.9, 85.0, 60.0, 0.0, -45.0] {
            for (yaw, roll) in [(45.0, 20.0), (-170.0, 160.0), (0.0, 0.0), (120.0, -75.0)] {
                let q = normalized(from_euler_deg(yaw, pitch, roll));
                let (a, b, c) = euler_degrees(q[0], q[1], q[2], q[3]);
                let back = normalized(from_euler_deg(a, b, c));
                let error = angle_deg(q, back);
                assert!(
                    error < 0.2,
                    "{yaw}/{pitch}/{roll} shown as {a}/{b}/{c}: {error}° off"
                );
            }
        }
    }
}
