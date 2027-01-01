//! The speaker editor (`#speakerEditSection`, `speakers.js`,
//! `listeners/speaker-editor-listeners.js`, `controls/speaker-test.js`): the
//! Edit and Test tabs of the selected speaker.
//!
//! Every edit goes into the layout document as a `speakerEdits` entry and is
//! then applied, exactly like the Tauri commands; the delay is the one field
//! that belongs to the speakers document instead.

use egui::{RichText, Ui};

use crate::app::StudioSpike;
use crate::host::commands::SharedState;
use crate::host::commands::{gain, speakers};
use crate::host::room_metres::{
    SpeakerPlacement, aligned_speaker_delays_ms, speaker_axis_from_metres, speaker_distance_m,
    speaker_metres, speaker_positions_for_delays, speaker_radius_for_metres,
};
use crate::host::services::speaker_test;
use crate::i18n::t;
use crate::model::app_state::{MeasuredFilterId, RoomRatio};
use crate::model::layouts::Speaker;
use crate::ui::asked::Asked;
use crate::ui::group::Group;
use crate::ui::widgets::{CoordCell, CoordRow};
use crate::ui::{section, theme, widgets};
use crate::view::gizmos::EditMode;

use super::row_glyphs::Filter;

/// The unsaved measured filter on show when a correction button was pressed.
/// A click is reported on release, by when a measurement may have come in
/// that the user had not seen: it is not the one they asked to replace.
#[derive(Default)]
pub(crate) struct CorrectionButtons {
    shown: Option<MeasuredFilterId>,
}

impl CorrectionButtons {
    /// The name of the filter with its Choose (0) and Remove (1) buttons: the
    /// one clicked, and the measured filter it was pressed over.
    fn show(
        &mut self,
        ui: &mut Ui,
        name: Option<&str>,
        measured: Option<MeasuredFilterId>,
    ) -> Option<(usize, Option<MeasuredFilterId>)> {
        let clicked = widgets::label_buttons_help(
            ui,
            name.unwrap_or(t("speaker.correction.none")),
            "help.outputCorrection.enabled",
            &[
                (t("speaker.correction.choose"), true),
                (t("speaker.correction.remove"), name.is_some()),
            ],
        );
        let action = clicked.map(|button| (button, self.shown.clone()));
        // What this frame draws is what the next press is made over.
        if !ui.input(|i| i.pointer.any_down()) {
            self.shown = measured;
        }
        action
    }
}

/// Which tab of the editor is showing (`body.speaker-tab-test`).
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerTab {
    #[default]
    Edit,
    Test,
}

/// Coordinate mode of the editor's two tables.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CoordMode {
    Cartesian,
    Polar,
}

/// The coordinates group's title: the web's label without the colon it
/// carries as a row label (`Coordinates:`, `Coordonnées :`, `座標：`).
pub(crate) fn coordinates_title() -> &'static str {
    t("speaker.coordinates").trim_end_matches([':', '：', ' ', '\u{a0}'])
}

/// A burst stops itself after two seconds; a toggle stops after a minute so a
/// test the user walked away from does not keep the room busy
/// (`speaker-test.js`).
/// The renderer expires the idle-feed arm after a keepalive window.

const TEST_MODES: &[(&str, &str)] = &[
    ("toggle", "speaker.testMode.toggle"),
    ("burst", "speaker.testMode.burst"),
    ("hold", "speaker.testMode.hold"),
];

const TEST_ISOLATIONS: &[(&str, &str)] = &[
    ("test_only", "speaker.testIsolation.testOnly"),
    ("with_programme", "speaker.testIsolation.withProgramme"),
    ("test_only_solo", "speaker.testIsolation.solo"),
];

/// `DEFAULT_SAMPLE_RATE_HZ`: the web converts delays to samples at 48 kHz,
/// whatever the output runs at, and the two readouts have to agree.
const DELAY_SAMPLE_RATE_HZ: f64 = 48_000.0;

/// The editor's two bulk delay tools (`speakerEditAutoDelayBtn`,
/// `speakerEditDelayToDistanceBtn`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayTool {
    /// Delay every speaker so all arrive with the farthest one.
    CalcDelays,
    /// Move every speaker along its direction until its distance matches its
    /// delay, the farthest speaker being the reference.
    DelayToDistance,
}

impl DelayTool {
    fn confirm_key(self) -> &'static str {
        match self {
            Self::CalcDelays => "confirm.calcDelays",
            Self::DelayToDistance => "confirm.delayToDist",
        }
    }

    fn label_key(self) -> &'static str {
        match self {
            Self::CalcDelays => "speaker.calcDelays",
            Self::DelayToDistance => "speaker.delayToDist",
        }
    }
}

impl StudioSpike {
    /// Shown only while a speaker is selected, like the web editor.
    pub(crate) fn speaker_editor(&mut self, ui: &mut Ui) {
        let Some(index) = self.selection.speaker else {
            return;
        };
        let (speaker, count, frozen, room) = {
            let live = self.host.read();
            let speakers = live.selected_speakers();
            let Some(speaker) = speakers.get(index).cloned() else {
                return;
            };
            (
                speaker,
                speakers.len(),
                live.app.speakers_read_only(),
                // The room the layout plays in: its metres are that room's,
                // on the headphone paths too.
                live.app.speaker_room(),
            )
        };
        // A section's header, with the row this editor is on at its right
        // end, so Up and Down have something to be read against.
        let position = format!("{} / {}", index + 1, count);
        section::pinned_header(ui, t("section.speakerEditor"), Some(&position));
        self.speaker_tabs(ui);
        if self.layout_row(ui, index, count, frozen) {
            self.speaker_name_edit.discard();
            return; // the captured index no longer identifies this speaker
        }
        match self.speaker_tab {
            SpeakerTab::Edit => self.speaker_edit_tab(ui, index, &speaker, &room, frozen),
            SpeakerTab::Test => self.speaker_test_tab(ui, index),
        }
    }

    fn speaker_tabs(&mut self, ui: &mut Ui) {
        if let Some(tab) = widgets::tab_bar(
            ui,
            &self.speaker_tab,
            &[
                (SpeakerTab::Edit, t("speakerTabs.edit")),
                (SpeakerTab::Test, t("speakerTabs.test")),
            ],
        ) {
            self.speaker_tab = tab;
            if tab == SpeakerTab::Edit {
                // Leaving the test pane stops whatever it started.
                self.stop_speaker_test();
            }
        }
    }

    /// Reorder and delete. Both rewrite the layout, so both are refused while
    /// the backend has the speakers frozen.
    fn layout_row(&mut self, ui: &mut Ui, index: usize, count: usize, frozen: bool) -> bool {
        let clicked = widgets::label_buttons_help(
            ui,
            t("speaker.layout"),
            "help.speaker.layout",
            &[
                (t("speaker.up"), !frozen && index > 0),
                (t("speaker.down"), !frozen && index + 1 < count),
                (t("speaker.delete"), !frozen),
            ],
        );
        match clicked {
            Some(0) => self.move_speaker(index, index - 1),
            Some(1) => self.move_speaker(index, index + 1),
            Some(2) => {
                speakers::control_speakers_remove(&self.host, index as i32);
                self.selection.speaker = None;
            }
            _ => {}
        }
        clicked.is_some()
    }

    /// The Edit tab: what the speaker is — its name, whether it takes part in
    /// panning — in rows, then a group for where it stands and one for what
    /// it puts out.
    fn speaker_edit_tab(
        &mut self,
        ui: &mut Ui,
        index: usize,
        speaker: &Speaker,
        room: &RoomRatio,
        frozen: bool,
    ) {
        let id = index as i32;
        let layout_key = self.host.read().app.selected_layout_key.clone();
        // While the gizmo holds this speaker, the readouts follow the pointer
        // rather than the state, as the web's editor did during a drag.
        let held = self.speaker_at_edit_pin(index, speaker);
        let speaker = held.as_ref().unwrap_or(speaker);
        ui.add_enabled_ui(!frozen, |ui| {
            let name = widgets::label_row_help(ui, t("common.name"), "help.speaker.name", |ui| {
                self.speaker_name_edit.show(
                    ui,
                    self.profile_edits.context(),
                    ("speaker-name", &layout_key, index),
                    &speaker.id,
                    "",
                    150.0,
                    false,
                )
            });
            if let Some(name) = name {
                let host = self.host.clone();
                name.commit(&host, |name| {
                    self.edit_speaker(id, "name", serde_json::json!(name))
                });
            }
            let mut spatialize = speaker.spatialize != 0;
            if widgets::switch_row_help(
                ui,
                t("speaker.spatialize"),
                "help.speaker.spatialize",
                &mut spatialize,
            ) {
                self.edit_speaker(id, "spatialize", serde_json::json!(spatialize));
            }

            // Coordinates: the mode in the bar; in the inset the table — the
            // web editor's two rows, normalised and metres, metres being
            // where the renderer places the normalised value in the room, so
            // only one of the pair is ever sent — and the 3D edit toggle.
            let mode = if speaker.coord_mode == "polar" {
                CoordMode::Polar
            } else {
                CoordMode::Cartesian
            };
            let mut chosen = mode;
            Group::new(coordinates_title())
                .help("help.speaker.position")
                .actions(|ui| {
                    if let Some(picked) = widgets::toggle_buttons(
                        ui,
                        &mode,
                        &[
                            (CoordMode::Cartesian, t("common.cartesianShort")),
                            (CoordMode::Polar, t("common.polarShort")),
                        ],
                    ) {
                        chosen = picked;
                    }
                })
                .show(ui, |ui| {
                    let edit_mode = match mode {
                        CoordMode::Cartesian => EditMode::Cartesian,
                        CoordMode::Polar => EditMode::Polar,
                    };
                    self.coord_table_with_gizmo(ui, edit_mode, frozen, |this, ui| match mode {
                        CoordMode::Cartesian => this.cartesian_table(ui, id, speaker, room),
                        CoordMode::Polar => this.polar_table(ui, id, speaker, room),
                    });
                });
            if chosen != mode {
                let value = match chosen {
                    CoordMode::Cartesian => "cartesian",
                    CoordMode::Polar => "polar",
                };
                self.edit_speaker(id, "coordMode", serde_json::json!(value));
            }

            // Output: the gain — realtime, like the master and the list rows —
            // then the delay, which belongs to the speakers document rather
            // than the layout, in milliseconds and in samples with the two
            // kept in step, and the bulk tools under them.
            Group::new(t("speaker.output")).show(ui, |ui| {
                let gain = {
                    let live = self.host.read();
                    live.app
                        .speaker_gains
                        .get(&index.to_string())
                        .copied()
                        .unwrap_or(1.0)
                };
                // A measurement companion's level noise that skips this gain:
                // the speaker plays at 0 dB whatever the gain says.
                let bypassed = self
                    .host
                    .read()
                    .measurement_noise
                    .is_some_and(|noise| noise.speaker == index && noise.gain_bypassed);
                let mut value = gain as f32;
                if widgets::value_slider_help_inactive(
                    ui,
                    t("speaker.gain"),
                    "help.speaker.gain",
                    &mut value,
                    0.0..=2.0,
                    0.01,
                    |v| crate::panels::audio::format_linear_as_db(Some(v as f64)),
                    bypassed.then(|| t("speaker.gainBypassed")),
                ) {
                    self.set_speaker_gain(index, value);
                }
                let mut delay = speaker.delay_ms as f32;
                widgets::label_row_help(ui, t("speaker.delayMs"), "help.speaker.delayMs", |ui| {
                    let field = egui::DragValue::new(&mut delay)
                        .speed(0.1)
                        .range(0.0..=f32::MAX);
                    if widgets::number_field(ui, widgets::FIELD_WIDTH, field).changed() {
                        self.set_speaker_delay(id, delay as f64);
                    }
                });
                let mut samples =
                    (speaker.delay_ms.max(0.0) / 1000.0 * DELAY_SAMPLE_RATE_HZ).round();
                widgets::label_row_help(
                    ui,
                    t("speaker.delaySamples"),
                    "help.speaker.delaySamples",
                    |ui| {
                        let field = egui::DragValue::new(&mut samples)
                            .speed(1.0)
                            .range(0.0..=f64::MAX)
                            .fixed_decimals(0);
                        if widgets::number_field(ui, widgets::FIELD_WIDTH, field).changed() {
                            self.set_speaker_delay(
                                id,
                                samples.round() * 1000.0 / DELAY_SAMPLE_RATE_HZ,
                            );
                        }
                    },
                );
                self.delay_tools_row(ui);
            });

            // Band: the two limits the crossover gives this speaker. Empty
            // limits mean full range, which is why they are optional in the
            // model and sent as zero to clear. The bar names the shape the two
            // make — full band included, so the line always reads — and draws
            // it as the glyph the speaker list carries, without the list's
            // cutoff labels: the numbers are in the two fields right below,
            // and stacked on the glyph they pushed it out of the bar and over
            // the first field's label.
            let (freq_low, freq_high) = (speaker.freq_low, speaker.freq_high);
            let filter = Filter::of(freq_low, freq_high);
            let band = Group::new(t("speaker.band"))
                .status(t(filter.title()), theme::TEXT_MUTED)
                .actions(move |ui| {
                    super::row_glyphs::filter_glyph(ui, filter);
                });
            band.show(ui, |ui| {
                self.frequency_row(
                    ui,
                    id,
                    t("speaker.freqLow"),
                    "help.speaker.freqLow",
                    "freqLow",
                    freq_low,
                );
                self.frequency_row(
                    ui,
                    id,
                    t("speaker.freqHigh"),
                    "help.speaker.freqHigh",
                    "freqHigh",
                    freq_high,
                );
            });

            self.correction_group(ui, index, speaker);
        });
    }

    /// Room correction: the filter file this output is convolved with, or
    /// the measured filter a measurement client set and no Save has written
    /// yet, and how the renderer loaded it, with the switch that turns every
    /// filter off at once (an A/B comparison at the same latency) in the
    /// bar. Last in the tab: its status line is the one thing here whose
    /// height moves.
    fn correction_group(&mut self, ui: &mut Ui, index: usize, speaker: &Speaker) {
        use crate::model::app_state::SpeakerCorrection;
        let (state, measured, bypassed, mut enabled) = {
            let live = self.host.read();
            let key = index.to_string();
            (
                live.app.speaker_corrections.get(&key).cloned(),
                live.app.speaker_live_corrections.get(&key).cloned(),
                live.app.correction_bypassed,
                live.option_bool("output_correction").unwrap_or(true),
            )
        };
        let file = speaker.correction_filter.as_deref();
        // The file's name only: a full path would push the buttons out of a
        // narrow panel, and the name is what tells two filters apart.
        let name = if measured.is_some() {
            Some(t("speaker.correction.live").to_owned())
        } else {
            file.map(|path| {
                std::path::Path::new(path)
                    .file_name()
                    .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
            })
        };
        let shown_enabled = enabled;
        let mut toggled = false;
        let mut action = None;
        Group::new(t("outputCorrection.enabled"))
            .help("help.outputCorrection.enabled")
            .actions(|ui| {
                toggled =
                    widgets::switch(ui, &mut enabled, t("outputCorrection.enabled")).changed();
            })
            .show(ui, |ui| {
                action = self.correction_buttons.show(ui, name.as_deref(), measured);
                if name.is_none() {
                    return;
                }
                match state {
                    Some(SpeakerCorrection::Loaded { taps, source_rate }) => widgets::note(
                        ui,
                        &t("speaker.correction.loaded")
                            .replace("{taps}", &taps.to_string())
                            .replace("{rate}", &source_rate.to_string()),
                    ),
                    Some(SpeakerCorrection::Failed { error }) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    t("speaker.correction.error").replace("{error}", &error),
                                )
                                .color(theme::WARN),
                            )
                            .wrap(),
                        );
                    }
                    Some(SpeakerCorrection::Pending) | None => {
                        widgets::note(ui, t("speaker.correction.pending"))
                    }
                }
                if !shown_enabled {
                    widgets::note(ui, t("speaker.correction.off"));
                } else if bypassed {
                    widgets::note(ui, t("speaker.correction.bypassed"));
                }
            });
        if toggled {
            self.set_option("output_correction", serde_json::json!(enabled));
        }
        match action {
            Some((0, replaces)) => {
                let rows: Vec<String> = self
                    .host
                    .read()
                    .selected_speakers()
                    .iter()
                    .map(|speaker| speaker.id.clone())
                    .collect();
                // The rows may have moved since this frame read its speaker:
                // the next one shows them, to click on.
                if rows.get(index) == Some(&speaker.id) {
                    self.pick_files(
                        ui.ctx(),
                        crate::ui::file_dialogs::Purpose::CorrectionFilter {
                            speaker: index,
                            rows,
                            replaces,
                        },
                        &["wav".to_owned()],
                    );
                }
            }
            Some((_, shown)) => crate::host::commands::speakers::clear_speaker_correction_filter(
                &self.host,
                index as i32,
                shown,
            ),
            None => {}
        }
    }

    /// The coordinate table with the "3D Edit" toggle at its right, as the
    /// web's `.coord-table-row` lays them out — the toggle centred on the
    /// table's height, a handle to the whole of it; under the table,
    /// right-aligned, on a panel too narrow for both. Shared with the channel
    /// editor.
    pub(crate) fn coord_table_with_gizmo(
        &mut self,
        ui: &mut Ui,
        wanted: EditMode,
        frozen: bool,
        table: impl FnOnce(&mut Self, &mut Ui),
    ) {
        let spacing = ui.spacing().item_spacing.x;
        let button_width = egui::WidgetText::from(t("speaker.edit3d"))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Button,
            )
            .size()
            .x
            + 2.0 * ui.spacing().button_padding.x;
        let table_min = widgets::coord_table_min_width(
            ui,
            &[t("speaker.normalizedCoords"), t("speaker.metersCoords")],
        );
        if ui.available_width() - button_width - spacing >= table_min {
            ui.horizontal(|ui| {
                let table_width = ui.available_width() - button_width - spacing;
                ui.vertical(|ui| {
                    ui.set_max_width(table_width);
                    table(self, ui);
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.gizmo_toggle(ui, wanted, frozen);
                });
            });
        } else {
            table(self, ui);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.gizmo_toggle(ui, wanted, frozen);
                });
            });
        }
    }

    /// The "3D Edit" toggle of the speaker and channel editors: it arms the
    /// gizmo for the mode being edited, and only one mode is ever armed — two
    /// sets of handles on one target would be two answers to the same
    /// question.
    fn gizmo_toggle(&mut self, ui: &mut Ui, wanted: EditMode, frozen: bool) {
        let gizmo = self.settings.gizmo;
        let armed = gizmo.mode == wanted
            && match wanted {
                EditMode::Cartesian => gizmo.cartesian_armed,
                EditMode::Polar => gizmo.polar_armed,
            };
        if ui
            .add_enabled(
                !frozen,
                egui::Button::selectable(armed, t("speaker.edit3d")),
            )
            .clicked()
        {
            let gizmo = &mut self.settings.gizmo;
            gizmo.mode = wanted;
            match wanted {
                EditMode::Cartesian => {
                    gizmo.cartesian_armed = !armed;
                    gizmo.polar_armed = false;
                }
                EditMode::Polar => {
                    gizmo.polar_armed = !armed;
                    gizmo.cartesian_armed = false;
                }
            }
        }
    }

    fn cartesian_table(&mut self, ui: &mut Ui, id: i32, speaker: &Speaker, room: &RoomRatio) {
        const KEYS: [&str; 3] = ["x", "y", "z"];
        let adm = [speaker.x, speaker.y, speaker.z];
        let meters = speaker_metres(room, speaker);
        let mut rows = [
            CoordRow {
                label: t("speaker.normalizedCoords"),
                help: None,
                cells: adm.map(|v| CoordCell::field(v as f32, 0.001, 3).in_range(-1.0..=1.0)),
            },
            CoordRow {
                label: t("speaker.metersCoords"),
                help: Some("help.speaker.positionMeters".into()),
                cells: meters.map(|v| CoordCell::field(v as f32, 0.01, 2)),
            },
        ];
        match widgets::coord_table(ui, ("speaker-cartesian", id), ["X", "Y", "Z"], &mut rows) {
            Some((0, axis, value)) => {
                self.edit_speaker(id, KEYS[axis], serde_json::json!(value.clamp(-1.0, 1.0)));
            }
            // Only the edited axis is sent: the room's warp is separable, so
            // the two others are what they were.
            Some((_, axis, metres)) => {
                let normalised = speaker_axis_from_metres(room, speaker, axis, f64::from(metres))
                    .clamp(-1.0, 1.0);
                self.edit_speaker(id, KEYS[axis], serde_json::json!(normalised));
            }
            None => {}
        }
    }

    fn polar_table(&mut self, ui: &mut Ui, id: i32, speaker: &Speaker, room: &RoomRatio) {
        // How far the renderer places the speaker, by its mode.
        let distance_m = speaker_distance_m(room, speaker);
        let mut rows = [
            CoordRow {
                label: t("speaker.normalizedCoords"),
                help: None,
                cells: [
                    CoordCell::field(speaker.azimuth_deg as f32, 0.1, 1),
                    CoordCell::field(speaker.elevation_deg as f32, 0.1, 1),
                    CoordCell::field(speaker.distance_m as f32, 0.001, 3).in_range(0.01..=f32::MAX),
                ],
            },
            // Only the distance has a length: the angles are what they are.
            // It has no floor of its own: the nearest a speaker stands is a
            // radius, whose length in metres goes with the room, and the
            // conversion holds what is typed to it.
            CoordRow {
                label: t("speaker.metersCoords"),
                help: Some("help.speaker.positionMeters".into()),
                cells: [
                    CoordCell::Empty,
                    CoordCell::Empty,
                    CoordCell::field(distance_m as f32, 0.01, 2),
                ],
            },
        ];
        match widgets::coord_table(ui, ("speaker-polar", id), ["Az°", "El°", "Dist"], &mut rows) {
            Some((0, 0, azimuth)) => self.edit_speaker(id, "azimuth", serde_json::json!(azimuth)),
            Some((0, 1, elevation)) => {
                self.edit_speaker(id, "elevation", serde_json::json!(elevation));
            }
            Some((0, _, distance)) => {
                self.edit_speaker(id, "distance", serde_json::json!(distance.max(0.01)));
            }
            // The radius at the speaker's own angles at which it stands that
            // many metres away.
            Some((_, _, metres)) => {
                let normalised = speaker_radius_for_metres(room, speaker, f64::from(metres));
                self.edit_speaker(id, "distance", serde_json::json!(normalised));
            }
            None => {}
        }
    }

    /// A band limit: empty means full range, so zero clears it — and shows as
    /// a dash rather than a 0 Hz corner.
    fn frequency_row(
        &mut self,
        ui: &mut Ui,
        id: i32,
        label: &str,
        help: &str,
        key: &'static str,
        current: Option<f32>,
    ) {
        let mut value = current.unwrap_or(0.0);
        widgets::label_row_help(ui, label, help, |ui| {
            let field = egui::DragValue::new(&mut value)
                .speed(10.0)
                .range(0.0..=f32::MAX)
                .custom_formatter(|v, _| {
                    if v > 0.0 {
                        format!("{v:.0} Hz")
                    } else {
                        "—".to_owned()
                    }
                })
                .custom_parser(|text| {
                    let text = text.trim().trim_end_matches("Hz").trim();
                    if text.is_empty() || text == "—" {
                        Some(0.0)
                    } else {
                        text.parse().ok()
                    }
                });
            let response = widgets::number_field(ui, widgets::FIELD_WIDTH, field);
            if response.changed() {
                // Zero is "no limit", not a 0 Hz corner.
                let sent = if value > 0.0 {
                    serde_json::json!(value)
                } else {
                    serde_json::Value::Null
                };
                self.edit_speaker(id, key, sent);
            }
            if current.is_none() {
                response.on_hover_text("full range");
            }
        });
    }

    /// The Test tab: one group, the pink-noise button in its bar and, in its
    /// inset, the trigger, the isolation and the level — global settings
    /// rather than this speaker's, so they sit beside the button instead of
    /// repeating for every speaker.
    fn speaker_test_tab(&mut self, ui: &mut Ui, index: usize) {
        let running = self.host.read().speaker_test.running == Some(index);
        let hold = self.speaker_test_mode == "hold";
        // What the button asked: `Some(true)` to start, `Some(false)` to stop.
        // Read after the group, whose bar borrows nothing of the editor.
        let mut wanted = None;
        Group::new(t("speaker.test"))
            .help("help.speaker.test")
            .actions(|ui| {
                let label = if running {
                    t("speaker.testStop")
                } else {
                    t("speaker.testPlay")
                };
                let button = ui.add(egui::Button::new(label).fill(if running {
                    theme::FILL_ACTIVE
                } else {
                    theme::FILL
                }));
                if hold {
                    // Hold: the test lasts exactly as long as the press.
                    let down = button.is_pointer_button_down_on();
                    if down && !running {
                        wanted = Some(true);
                    } else if running && !down {
                        wanted = Some(false);
                    }
                } else if button.clicked() {
                    wanted = Some(!running);
                }
            })
            .show(ui, |ui| {
                let mode = self.speaker_test_mode.clone();
                if let Some(chosen) = select_row(
                    ui,
                    t("speaker.testMode"),
                    "help.speaker.testMode",
                    "speaker-test-mode",
                    &mode,
                    TEST_MODES,
                ) {
                    self.speaker_test_mode = chosen;
                }
                let isolation = self.speaker_test_isolation.clone();
                if let Some(chosen) = select_row(
                    ui,
                    t("speaker.testIsolation"),
                    "help.speaker.testIsolation",
                    "speaker-test-isolation",
                    &isolation,
                    TEST_ISOLATIONS,
                ) {
                    self.speaker_test_isolation = chosen;
                }
                let mut level = self.speaker_test_level_db;
                if widgets::value_slider_help(
                    ui,
                    t("speaker.testLevel"),
                    "help.speaker.testLevel",
                    &mut level,
                    -60.0..=0.0,
                    1.0,
                    |v| format!("{v:.0} dBFS"),
                ) {
                    self.speaker_test_level_db = level;
                }
            });
        match wanted {
            Some(true) => self.start_speaker_test(index),
            Some(false) => self.stop_speaker_test(),
            None => {}
        }
    }

    /// Start the test on a speaker. The core arms the safety window and stops
    /// it on its own clock, whatever is on screen.
    fn start_speaker_test(&mut self, index: usize) {
        speaker_test::start(
            &self.host,
            index,
            self.speaker_test_level_db,
            self.speaker_test_isolation.clone(),
            &self.speaker_test_mode,
        );
    }

    pub(crate) fn stop_speaker_test(&mut self) {
        speaker_test::stop(&self.host);
    }

    /// A test running on another speaker follows a new selection in toggle
    /// mode, and stops in the others (`onSpeakerSelectionChanged`).
    pub(crate) fn follow_speaker_selection(&mut self) {
        let Some(running) = self.host.read().speaker_test.running else {
            return;
        };
        match self.selection.speaker {
            Some(index) if index == running => {}
            Some(index) if self.speaker_test_mode == "toggle" => {
                self.start_speaker_test(index);
            }
            _ => self.stop_speaker_test(),
        }
    }

    /// The renderer's input-to-output chain is kept warm while the Test pane
    /// is open on a speaker, so a test is audible with nothing playing. The
    /// arm expires renderer-side, hence the re-arm.
    pub(crate) fn declare_idle_feed_interest(&mut self) {
        // Two things ask for it (`test-idle-feed.js`), and both are keyed on
        // the editor being *open* rather than merely configured, so a restored
        // preference cannot make the host talk to a live renderer at startup.
        // The core holds the arm and renews it.
        use crate::host::services::interests::{FeedClient, set_idle_feed_wanted};
        set_idle_feed_wanted(
            &self.host,
            FeedClient::SpeakerTest,
            self.speaker_tab == SpeakerTab::Test && self.selection.speaker.is_some(),
        );
        set_idle_feed_wanted(
            &self.host,
            FeedClient::ObjectTest,
            self.object_test_editor_open(),
        );
    }

    /// "Delay tools": the two bulk tools, each asking before it runs.
    fn delay_tools_row(&mut self, ui: &mut Ui) {
        let tools = [DelayTool::CalcDelays, DelayTool::DelayToDistance];
        let clicked = widgets::label_buttons_help(
            ui,
            t("speaker.delayTools"),
            "help.speaker.delayTools",
            &tools.map(|tool| (t(tool.label_key()), true)),
        );
        if let Some(index) = clicked {
            self.delay_tool_confirm = Some(Asked::new(&self.host, tools[index]));
        }
    }

    /// Delay belongs to the speakers document, not the layout.
    fn set_speaker_delay(&mut self, id: i32, delay_ms: f64) {
        speakers::control_speaker_delay(&self.host, id, delay_ms as f32);
    }

    /// The web asks with `window.confirm`; here a modal with the same text.
    pub(crate) fn delay_tool_modal(&mut self, ctx: &egui::Context) {
        let Some(tool) = Asked::current(&mut self.delay_tool_confirm, &self.host) else {
            return;
        };
        let mut run = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::unique("delay-tool-confirm"))
            .frame(widgets::modal_frame())
            .show(ctx, |ui| {
                ui.set_max_width(340.0);
                for line in t(tool.confirm_key()).split('\n') {
                    if line.is_empty() {
                        ui.add_space(theme::ROW_GAP);
                    } else {
                        ui.label(line);
                    }
                }
                ui.add_space(theme::PANEL_GAP);
                ui.horizontal(|ui| {
                    cancel = ui.button(t("common.cancel")).clicked();
                    run = ui
                        .button(RichText::new(t(tool.label_key())).color(theme::WARN))
                        .clicked();
                });
            });
        if run {
            Asked::accept(&mut self.delay_tool_confirm, &self.host, |tool| {
                run_delay_tool(&self.host, tool)
            });
        }
        if cancel || modal.should_close() {
            self.delay_tool_confirm = None;
        }
    }

    /// One field of one speaker in the layout document, then apply.
    /// The three coordinates in one edit, which is what a drag produces: three
    /// separate edits would be three layout applies for one move.
    pub(crate) fn edit_speaker_position(&mut self, id: i32, adm: [f64; 3]) {
        speakers::apply_layout_document(
            &self.host,
            serde_json::json!({
                "speakerEdits": [{
                    "id": id.max(0),
                    "coordMode": "cartesian",
                    "x": adm[0],
                    "y": adm[1],
                    "z": adm[2],
                }]
            }),
        );
    }

    fn edit_speaker(&mut self, id: i32, key: &str, value: serde_json::Value) {
        speakers::apply_layout_document(
            &self.host,
            serde_json::json!({ "speakerEdits": [{ "id": id.max(0), key: value }] }),
        );
    }

    pub(crate) fn move_speaker(&mut self, from: usize, to: usize) {
        speakers::control_speakers_move(&self.host, from as i32, to as i32);
        self.selection.speaker = Some(to);
    }

    /// `control_speaker_gain`: realtime, stamped so the renderer can drop a
    /// stale update.
    pub(crate) fn set_speaker_gain(&mut self, index: usize, gain: f32) {
        gain::control_speaker_gain(&self.host, index as i32, gain);
    }
}

/// Label on the left, a select on the right. Returns the new value.
fn select_row(
    ui: &mut Ui,
    label: &str,
    help: &str,
    id: &str,
    current: &str,
    options: &[(&str, &str)],
) -> Option<String> {
    let mut chosen = current.to_owned();
    widgets::label_row_help(ui, label, help, |ui| {
        widgets::bounded_combo(ui, 160.0, |ui, w| {
            egui::ComboBox::from_id_salt(id)
                .selected_text(t(options
                    .iter()
                    .find(|(v, _)| *v == current)
                    .map(|(_, key)| *key)
                    .unwrap_or(options[0].1)))
                .width(w)
                .truncate()
                .show_ui(ui, |ui| {
                    for (value, key) in options {
                        ui.selectable_value(&mut chosen, (*value).to_owned(), t(key));
                    }
                })
        });
    });
    (chosen != current).then_some(chosen)
}
fn run_delay_tool(host: &SharedState, tool: DelayTool) {
    let (speakers, frozen, room) = {
        let live = host.read();
        (
            live.selected_speakers().to_vec(),
            live.app.speakers_read_only(),
            live.app.speaker_room(),
        )
    };
    if frozen || speakers.is_empty() {
        return;
    }
    // Both tools measure each speaker where it stands in the room.
    match tool {
        DelayTool::CalcDelays => {
            let edits: Vec<serde_json::Value> = aligned_speaker_delays_ms(&room, &speakers)
                .into_iter()
                .enumerate()
                .map(|(id, delay_ms)| serde_json::json!({ "id": id, "delayMs": delay_ms }))
                .collect();
            speakers::control_speakers_config(host, serde_json::json!({ "speakerEdits": edits }));
        }
        DelayTool::DelayToDistance => {
            // Each speaker moved to its new distance in the room, in its
            // own mode, one layout edit for the lot.
            let edits: Vec<serde_json::Value> = speaker_positions_for_delays(&room, &speakers)
                .into_iter()
                .enumerate()
                .map(|(id, placement)| match placement {
                    SpeakerPlacement::Cartesian(at) => serde_json::json!({
                        "id": id,
                        "coordMode": "cartesian",
                        "x": at[0],
                        "y": at[1],
                        "z": at[2],
                    }),
                    SpeakerPlacement::Polar(distance) => serde_json::json!({
                        "id": id,
                        "distance": distance,
                    }),
                })
                .collect();
            speakers::apply_layout_document(host, serde_json::json!({ "speakerEdits": edits }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A measurement that comes in between the press and the release of
    /// Choose or Remove is not the filter the button was pressed over.
    #[test]
    fn a_correction_button_names_the_filter_it_was_pressed_over() {
        let filter = |hash: &str| {
            Some(MeasuredFilterId {
                hash: hash.into(),
                source_rate: 48_000,
            })
        };
        for (button, text) in ["speaker.correction.choose", "speaker.correction.remove"]
            .into_iter()
            .enumerate()
        {
            for before in [None, filter("seen")] {
                let ctx = egui::Context::default();
                let mut buttons = CorrectionButtons::default();
                let mut at = egui::Pos2::ZERO;
                let mut frame = |measured: &Option<MeasuredFilterId>, pressed: Option<bool>| {
                    let mut input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(600.0, 200.0),
                        )),
                        ..Default::default()
                    };
                    if let Some(pressed) = pressed {
                        input.events = vec![
                            egui::Event::PointerMoved(at),
                            egui::Event::PointerButton {
                                pos: at,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: Default::default(),
                            },
                        ];
                    }
                    let mut action = None;
                    let mut output = ctx.run_ui(input, |ui| {
                        action = buttons.show(ui, Some("filter"), measured.clone());
                    });
                    output.textures_delta.clear();
                    for shape in &output.shapes {
                        if let egui::Shape::Text(shape) = &shape.shape
                            && shape.galley.text() == t(text)
                        {
                            at = shape.visual_bounding_rect().center();
                        }
                    }
                    action
                };
                assert_eq!(frame(&before, None), None);
                assert_eq!(frame(&before, Some(true)), None);
                assert_eq!(
                    frame(&filter("new"), Some(false)),
                    Some((button, before.clone())),
                    "came in during the click"
                );
                assert_eq!(frame(&filter("new"), Some(true)), None);
                assert_eq!(
                    frame(&filter("new"), Some(false)),
                    Some((button, filter("new"))),
                    "on show before the press"
                );
            }
        }
    }
}
