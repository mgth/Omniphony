//! The speaker editor (`#speakerEditSection`, `speakers.js`,
//! `listeners/speaker-editor-listeners.js`, `controls/speaker-test.js`): the
//! Edit and Test tabs of the selected speaker.
//!
//! Every edit goes into the layout document as a `speakerEdits` entry and is
//! then applied, exactly like the Tauri commands; the delay is the one field
//! that belongs to the speakers document instead.

use egui::{RichText, Ui};

use crate::app::StudioSpike;
use crate::host::commands::{gain, speakers};
use crate::host::services::speaker_test;
use crate::i18n::t;
use crate::model::layouts::Speaker;
use crate::ui::group::Group;
use crate::ui::widgets::{CoordCell, CoordRow};
use crate::ui::{section, theme, widgets};
use crate::view::gizmos::EditMode;

use super::row_glyphs::Filter;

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

/// `SPEED_OF_SOUND_M_S` of the web's delay tools.
const SPEED_OF_SOUND_M_S: f64 = 343.0;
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

/// `computeAndApplySpeakerDelays`: the delay, in ms rounded to the µs, that
/// aligns each speaker at `distances_m` with the farthest one.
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

/// `adjustSpeakerDistancesFromDelays`: the distance, in room units, each
/// speaker should sit at so that its delay is the path it is short of the
/// farthest speaker. Never closer than 0.01.
fn distances_from_delays(distances_m: &[f64], delays_ms: &[f64], scale_m: f64) -> Vec<f64> {
    let reference = distances_m.iter().copied().fold(0.01, f64::max);
    delays_ms
        .iter()
        .map(|delay| {
            let shortfall = delay.max(0.0) / 1000.0 * SPEED_OF_SOUND_M_S;
            ((reference - shortfall) / scale_m).max(0.01)
        })
        .collect()
}

impl StudioSpike {
    /// Shown only while a speaker is selected, like the web editor.
    pub(crate) fn speaker_editor(&mut self, ui: &mut Ui) {
        let Some(index) = self.selection.speaker else {
            return;
        };
        let (speaker, count, frozen, scale_m) = {
            let live = self.host.read();
            let speakers = live.selected_speakers();
            let Some(speaker) = speakers.get(index).cloned() else {
                return;
            };
            (
                speaker,
                speakers.len(),
                live.app.speakers_read_only(),
                live.app.room_ratio.scale_m.max(0.001),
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
            SpeakerTab::Edit => self.speaker_edit_tab(ui, index, &speaker, scale_m, frozen),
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
        scale_m: f64,
        frozen: bool,
    ) {
        let id = index as i32;
        let layout_key = self.host.read().app.selected_layout_key.clone();
        // While the gizmo holds this speaker, the readouts follow the pointer
        // rather than the state, as the web's editor did during a drag.
        let held = self.speaker_at_edit_pin(index, speaker);
        let speaker = held.as_ref().unwrap_or(speaker);
        ui.add_enabled_ui(!frozen, |ui| {
            // Typed where it can be committed: not while a connection is
            // being made or the renderer's values are awaited.
            let settled =
                crate::host::commands::layout_io::DraftContext::fields_settled(&self.host);
            // The field of a speaker renamed from here stays the same field
            // when the renderer answers with the name asked for: what is
            // typed next, and Undo, are not lost to that answer. Any other
            // name at this place is another speaker.
            let (identity, another) =
                name_field_identity(&mut self.speaker_renamed, index, &speaker.id);
            if another {
                // Whatever was being typed was for the speaker of before,
                // even when this one shows the name the field was opened
                // on.
                self.speaker_name_edit.discard();
            }
            let name = widgets::label_row_help(ui, t("common.name"), "help.speaker.name", |ui| {
                ui.add_enabled_ui(settled, |ui| {
                    self.speaker_name_edit.show(
                        ui,
                        // Of the speaker, not of its place: a layout replaced
                        // puts another one there, which has no draft.
                        ("speaker-name", &layout_key, index, &identity),
                        &speaker.id,
                        "",
                        150.0,
                        false,
                    )
                })
                .inner
            });
            if let Some(name) = name {
                // Typed text: committed only to the session and profile it
                // was typed for (the other speaker edits are immediate),
                // and to the speaker it was typed over.
                let mut renamed = false;
                let asked = name.clone();
                self.commit_draft(|host| {
                    renamed = speakers::rename_speaker_shown(host, index, &speaker.id, name);
                });
                if renamed {
                    let mut names = match self.speaker_renamed.take() {
                        Some((_, _, names)) => names,
                        None => vec![speaker.id.clone()],
                    };
                    names.push(asked);
                    self.speaker_renamed = Some((index, identity, names));
                }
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
            // web editor's two rows, normalised and metres, metres being the
            // normalised value times the room scale, so only one of the pair
            // is ever sent — and the 3D edit toggle.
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
                        CoordMode::Cartesian => this.cartesian_table(ui, id, speaker, scale_m),
                        CoordMode::Polar => this.polar_table(ui, id, speaker, scale_m),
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
                live.app.speaker_live_corrections.contains(&key),
                live.app.correction_bypassed,
                live.option_bool("output_correction").unwrap_or(true),
            )
        };
        let file = speaker.correction_filter.as_deref();
        // The file's name only: a full path would push the buttons out of a
        // narrow panel, and the name is what tells two filters apart.
        let name = if measured {
            Some(t("speaker.correction.live").to_owned())
        } else {
            file.map(|path| {
                std::path::Path::new(path)
                    .file_name()
                    .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
            })
        };
        let has_filter = measured || file.is_some();
        let shown_enabled = enabled;
        let mut toggled = false;
        let mut action = None;
        // A filter is chosen or removed for the speaker shown: not while a
        // connection is being made or the renderer's values are awaited,
        // when it would be refused.
        let settled = crate::host::commands::layout_io::DraftContext::fields_settled(&self.host);
        // The file chosen is a path of this machine.
        let local = crate::host::commands::app::renderer_is_local(&self.host);
        let can_pick = self.frame_picker_opens(true);
        Group::new(t("outputCorrection.enabled"))
            .help("help.outputCorrection.enabled")
            .actions(|ui| {
                toggled =
                    widgets::switch(ui, &mut enabled, t("outputCorrection.enabled")).changed();
            })
            .show(ui, |ui| {
                // Of the speaker shown: a press released after another
                // speaker took this place is no click on that one's filter.
                action = ui
                    .push_id((&speaker.id, index), |ui| {
                        widgets::label_buttons_help(
                            ui,
                            name.as_deref().unwrap_or(t("speaker.correction.none")),
                            "help.outputCorrection.enabled",
                            &[
                                (t("speaker.correction.choose"), can_pick),
                                (t("speaker.correction.remove"), has_filter && settled),
                            ],
                        )
                    })
                    .inner;
                if !local {
                    widgets::note(ui, t("files.pickRemote"));
                }
                if !has_filter {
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
            Some(0) => self.pick_files(
                ui.ctx(),
                crate::ui::file_dialogs::Purpose::CorrectionFilter {
                    speaker: index,
                    name: speaker.id.clone(),
                },
                &["wav".to_owned()],
            ),
            // Through the drafts' guard, and for the speaker shown here.
            Some(1) => {
                self.commit_draft(|host| {
                    crate::host::commands::speakers::speaker_correction_filter_for(
                        host,
                        index,
                        &speaker.id,
                        None,
                    );
                });
            }
            _ => {}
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

    fn cartesian_table(&mut self, ui: &mut Ui, id: i32, speaker: &Speaker, scale_m: f64) {
        const KEYS: [&str; 3] = ["x", "y", "z"];
        let adm = [speaker.x, speaker.y, speaker.z];
        let mut rows = [
            CoordRow {
                label: t("speaker.normalizedCoords"),
                help: None,
                cells: adm.map(|v| CoordCell::field(v as f32, 0.001, 3).in_range(-1.0..=1.0)),
            },
            CoordRow {
                label: t("speaker.metersCoords"),
                help: Some("help.speaker.positionMeters".into()),
                cells: adm.map(|v| CoordCell::field((v * scale_m) as f32, 0.01, 2)),
            },
        ];
        match widgets::coord_table(ui, ("speaker-cartesian", id), ["X", "Y", "Z"], &mut rows) {
            Some((0, axis, value)) => {
                self.edit_speaker(id, KEYS[axis], serde_json::json!(value.clamp(-1.0, 1.0)));
            }
            Some((_, axis, metres)) => {
                let normalised = (f64::from(metres) / scale_m).clamp(-1.0, 1.0);
                self.edit_speaker(id, KEYS[axis], serde_json::json!(normalised));
            }
            None => {}
        }
    }

    fn polar_table(&mut self, ui: &mut Ui, id: i32, speaker: &Speaker, scale_m: f64) {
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
            CoordRow {
                label: t("speaker.metersCoords"),
                help: Some("help.speaker.positionMeters".into()),
                cells: [
                    CoordCell::Empty,
                    CoordCell::Empty,
                    CoordCell::field((speaker.distance_m * scale_m) as f32, 0.01, 2)
                        .in_range(0.01..=f32::MAX),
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
            Some((_, _, metres)) => {
                let normalised = (f64::from(metres) / scale_m).max(0.01);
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
            &tools.map(|tool| (t(tool.label_key()), self.commits_settled())),
        );
        if let Some(index) = clicked {
            self.delay_tool_confirm = Some(tools[index]);
        }
    }

    /// Delay belongs to the speakers document, not the layout.
    fn set_speaker_delay(&mut self, id: i32, delay_ms: f64) {
        speakers::control_speaker_delay(&self.host, id, delay_ms as f32);
    }

    /// The web asks with `window.confirm`; here a modal with the same text.
    pub(crate) fn delay_tool_modal(&mut self, ctx: &egui::Context) {
        let Some(tool) = self.delay_tool_confirm else {
            return;
        };
        let mut run = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("delay-tool-confirm"))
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
            // For the layout the question was asked about, and not behind
            // a reconnection.
            self.commit_draft(|host| run_delay_tool(host, tool));
        }
        if run || cancel || modal.should_close() {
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

/// Run a bulk delay tool on the speakers selected.
fn run_delay_tool(host: &crate::host::commands::SharedState, tool: DelayTool) {
    let (speakers, frozen, scale_m) = {
        let live = host.read();
        (
            live.selected_speakers().to_vec(),
            live.app.speakers_read_only(),
            live.app.room_ratio.scale_m.max(0.01),
        )
    };
    if frozen || speakers.is_empty() {
        return;
    }
    let distances_m: Vec<f64> = speakers
        .iter()
        .map(|s| s.distance_m.max(0.0) * scale_m)
        .collect();
    match tool {
        DelayTool::CalcDelays => {
            let edits: Vec<serde_json::Value> = aligned_delays_ms(&distances_m)
                .into_iter()
                .enumerate()
                .map(|(id, delay_ms)| serde_json::json!({ "id": id, "delayMs": delay_ms }))
                .collect();
            speakers::control_speakers_config(host, serde_json::json!({ "speakerEdits": edits }));
        }
        DelayTool::DelayToDistance => {
            let delays: Vec<f64> = speakers.iter().map(|s| s.delay_ms).collect();
            let targets = distances_from_delays(&distances_m, &delays, scale_m);
            // Along each speaker's own direction: its position scaled to
            // the new distance, one layout edit for the lot.
            let edits: Vec<serde_json::Value> = speakers
                .iter()
                .zip(targets)
                .enumerate()
                .map(|(id, (s, target))| {
                    let norm = (s.x * s.x + s.y * s.y + s.z * s.z).sqrt();
                    let dir = if norm > 1e-6 {
                        [s.x / norm, s.y / norm, s.z / norm]
                    } else {
                        [1.0, 0.0, 0.0]
                    };
                    serde_json::json!({
                        "id": id,
                        "coordMode": "cartesian",
                        "x": dir[0] * target,
                        "y": dir[1] * target,
                        "z": dir[2] * target,
                    })
                })
                .collect();
            speakers::apply_layout_document(host, serde_json::json!({ "speakerEdits": edits }));
        }
    }
}

/// The identity of the name field for the speaker shown at `index` under
/// the name `shown`, and whether it is another speaker than the one a
/// rename was following. `renamed` is the rename in progress: the place,
/// the name the field was opened on, and the names the speaker may show
/// while the renderer answers. The field keeps the identity it was opened
/// under along that sequence only; a name outside it at this place is
/// another speaker's, even the very name the field was opened on (a layout
/// replaced meanwhile may hold one).
fn name_field_identity(
    renamed: &mut Option<(usize, String, Vec<String>)>,
    index: usize,
    shown: &str,
) -> (String, bool) {
    match renamed {
        Some((at, opened_on, names)) if *at == index && names.iter().any(|n| n == shown) => {
            // Answered up to this name: the names of before it are no
            // longer this speaker's, and another one showing them is
            // another. The ones asked for after it are still to come.
            if let Some(at) = names.iter().position(|name| name == shown) {
                names.drain(..at);
            }
            (opened_on.clone(), false)
        }
        _ => (shown.to_owned(), renamed.take().is_some()),
    }
}

#[cfg(test)]
mod tests {
    use super::{aligned_delays_ms, distances_from_delays, name_field_identity};

    /// The name field stays the same one along a rename (the name it was
    /// opened on, the one asked, the answer) and nowhere else: a speaker
    /// showing the name the field was opened on, once the rename was
    /// answered, is another speaker, and what was being typed is not its.
    #[test]
    fn the_name_field_follows_its_rename_and_no_other_speaker() {
        let mut renamed = Some((
            0,
            "Left".to_owned(),
            vec!["Left".to_owned(), "Leftx".into()],
        ));
        // Not answered yet, then answered: the same field.
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Left"),
            ("Left".into(), false)
        );
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Leftx"),
            ("Left".into(), false)
        );
        // A layout replaced meanwhile holds its own Left at this place.
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Left"),
            ("Left".into(), true)
        );
        assert_eq!(renamed, None);
        // No rename in progress: nothing to end.
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Left"),
            ("Left".into(), false)
        );

        // Two renames asked before either answer: the first answer retires
        // the name of before it, the second the first.
        let mut renamed = Some((
            0,
            "Left".to_owned(),
            vec!["Left".to_owned(), "Leftx".into(), "Leftz".into()],
        ));
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Leftx"),
            ("Left".into(), false)
        );
        assert_eq!(
            name_field_identity(&mut renamed.clone(), 0, "Left"),
            ("Left".into(), true)
        );
        assert_eq!(
            name_field_identity(&mut renamed, 0, "Leftz"),
            ("Left".into(), false)
        );
        assert_eq!(
            name_field_identity(&mut renamed.clone(), 0, "Leftx"),
            ("Leftx".into(), true)
        );

        // Any other name at the place, and the same name at another place.
        let chain = || {
            Some((
                0,
                "Left".to_owned(),
                vec!["Left".to_owned(), "Leftx".into()],
            ))
        };
        assert_eq!(
            name_field_identity(&mut chain(), 0, "Sub"),
            ("Sub".into(), true)
        );
        assert_eq!(
            name_field_identity(&mut chain(), 1, "Leftx"),
            ("Leftx".into(), true)
        );
    }

    #[test]
    fn nearer_speakers_wait_for_the_farthest() {
        // 3.43 m of path is 10 ms of sound.
        let delays = aligned_delays_ms(&[3.43, 0.0, 1.715]);
        assert_eq!(delays, vec![0.0, 10.0, 5.0]);
    }

    #[test]
    fn delays_move_speakers_back_to_the_distance_they_stand_for() {
        let distances_m = [3.43, 3.43];
        // Scale 2 m per unit: the reference 3.43 m is 1.715 units.
        let targets = distances_from_delays(&distances_m, &[0.0, 5.0], 2.0);
        assert!((targets[0] - 1.715).abs() < 1e-9);
        assert!((targets[1] - 0.8575).abs() < 1e-9);
        // Round trip: the delays computed from the new distances are the
        // delays that were asked for.
        let back = aligned_delays_ms(&targets.iter().map(|t| t * 2.0).collect::<Vec<_>>());
        assert_eq!(back, vec![0.0, 5.0]);
        // A delay longer than the room is clamped, not negative.
        assert_eq!(distances_from_delays(&[1.0], &[1000.0], 1.0), vec![0.01]);
    }
}
