//! DRC and loudness (`#drcSection`, `controls/drc.js`): the compression mode
//! and its weight, the loudness switch, the dialogue level of streams that
//! carry their dialogue apart, and the gain gauge the renderer reports while
//! metering is on.

use egui::{Color32, RichText, Ui};

use crate::app::StudioApp;
use crate::host::commands::{engine, gain};
use crate::i18n::t;
use crate::ui::group::Group;
use crate::ui::section::Section;
use crate::ui::{theme, widgets};

/// Gauge colour by correction, from `controls/drc.js`.
fn gauge_colour(db: f64) -> Color32 {
    if db > 1.0 {
        Color32::from_rgb(0x33, 0xb5, 0xe5)
    } else if db < -12.0 {
        Color32::from_rgb(0xff, 0x44, 0x44)
    } else if db < -6.0 {
        Color32::from_rgb(0xff, 0xbb, 0x33)
    } else {
        Color32::from_rgb(0x00, 0xc8, 0x51)
    }
}

impl StudioApp {
    pub(crate) fn drc_section(&mut self, ui: &mut Ui) {
        let (dialogue_db, dialogue) = {
            let live = self.host.read();
            (
                live.option_f64("dialogue_gain_db").unwrap_or(0.0) as f32,
                live.app.dialogue_tag().map(dialogue_note),
            )
        };
        // `None` for a renderer that does not know the option.
        let (assume, assumed_db) = {
            let live = self.host.read();
            let on = live.option_bool("assume_dialogue_level").unwrap_or(false);
            (
                live.declares_option("assume_dialogue_level").then_some(on),
                live.option_f64("assumed_dialogue_level_db")
                    .unwrap_or(-27.0) as f32,
            )
        };
        let (mode, modes, weight, loudness, metering, gain, source, assumed) = {
            let live = self.host.read();
            (
                live.app
                    .drc_mode
                    .clone()
                    .unwrap_or_else(|| "Off".to_owned()),
                live.app.supported_drc_modes.clone(),
                live.app.drc_weight.unwrap_or(1.0),
                live.app.loudness.unwrap_or(0) != 0,
                live.app.osc_metering_enabled.unwrap_or(0) != 0,
                live.drc_gain,
                live.app.loudness_source,
                live.app.loudness_assumed,
            )
        };
        let summary = format!(
            "{mode} ({}%) | Loudness {}",
            (weight * 100.0).round(),
            if loudness { "ON" } else { "OFF" }
        );
        let mut section = Section::new("drcSection", "section.drc")
            .icon(&crate::ui::icons::SECTION_DRC)
            .info("drc")
            .summary(summary);
        // The gauge sits in the header, as `#drcGaugeRow` does, so it stays
        // in view with the section folded. It only means something while the
        // renderer is metering, so it follows that switch like the web does.
        if metering {
            section = section.header_widget(move |ui| drc_gauge(ui, gain));
        }
        section.show(ui, |ui| {
            // The mode list is the renderer's, plus whatever it currently
            // reports, so an unknown mode is never silently dropped.
            let mut options = modes.clone();
            if !options.iter().any(|m| *m == mode) {
                options.push(mode.clone());
            }
            if options.is_empty() {
                options.push("Off".to_owned());
            }
            // DRC: the mode in the bar, its weight in the inset.
            let mut chosen = mode.clone();
            let mut percent = (weight * 100.0).round();
            let weight_changed = Group::new(t("input.drc"))
                .help("help.drc.mode")
                .actions(|ui| {
                    widgets::bounded_combo(ui, 120.0, |ui, w| {
                        egui::ComboBox::from_id_salt("drc-mode")
                            .selected_text(&mode)
                            .width(w)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for option in &options {
                                    ui.selectable_value(&mut chosen, option.clone(), option);
                                }
                            })
                    });
                })
                .show(ui, |ui| {
                    widgets::value_slider_help(
                        ui,
                        t("input.drc_weight"),
                        "help.drc.weight",
                        &mut percent,
                        0.0..=100.0,
                        1.0,
                        |v| format!("{v:.0}%"),
                    )
                });
            if chosen != mode {
                engine::control_drc_mode(&self.host, chosen);
            }
            if weight_changed {
                engine::control_drc_weight(&self.host, (percent / 100.0) as f32);
            }

            // Loudness: the switch in the bar, in the inset what it measures
            // and the level to assume of a stream that states none.
            let mut on = loudness;
            let (mut assume_on, mut level) = (assume.unwrap_or(false), assumed_db);
            Group::new(t("section.loudness"))
                .help("help.drc.loudness")
                .actions(|ui| {
                    widgets::switch(ui, &mut on, t("section.loudness"));
                })
                .show(ui, |ui| {
                    for line in loudness_lines(source, assumed, gain) {
                        widgets::note(ui, &line);
                    }
                    if assume.is_none() {
                        return;
                    }
                    ui.add_enabled_ui(loudness, |ui| {
                        widgets::switch_row_help(
                            ui,
                            t("input.assume_dialogue_level"),
                            "help.drc.assumeDialogueLevel",
                            &mut assume_on,
                        );
                        ui.add_enabled_ui(assume_on, |ui| {
                            widgets::value_slider(
                                ui,
                                t("input.assumed_dialogue_level"),
                                &mut level,
                                -31.0..=-1.0,
                                1.0,
                                |v| format!("{v:.0} dBFS"),
                            );
                        });
                    });
                });
            if on != loudness {
                gain::control_loudness(&self.host, i32::from(on));
            }
            if assume.is_some_and(|assume| assume != assume_on) {
                self.set_option("assume_dialogue_level", serde_json::json!(assume_on));
            }
            if level != assumed_db {
                self.set_option("assumed_dialogue_level_db", serde_json::json!(level));
            }

            // Dialogue level: always laid out, so the section keeps its
            // height when a stream with separate dialogue starts or ends;
            // usable only while one plays.
            let mut db = dialogue_db;
            let db_changed = Group::new(t("input.dialogue"))
                .help("help.drc.dialogueGain")
                .show(ui, |ui| {
                    let changed = ui
                        .add_enabled_ui(dialogue.is_some(), |ui| {
                            widgets::value_slider_help(
                                ui,
                                t("input.dialogue_gain"),
                                "help.drc.dialogueGain",
                                &mut db,
                                -12.0..=12.0,
                                0.5,
                                format_db,
                            )
                        })
                        .inner;
                    widgets::note(
                        ui,
                        dialogue
                            .as_deref()
                            .unwrap_or("No separate dialogue in this stream"),
                    );
                    changed
                });
            if db_changed {
                self.set_option("dialogue_gain_db", serde_json::json!(db));
            }
        });
    }
}

/// What the note under the dialogue level says about the stream's dialogue:
/// its name, its language and how many channels carry it.
fn dialogue_note(tag: &crate::model::app_state::ChannelTag) -> String {
    let name = crate::view::objects::tag_name(tag);
    let channels = tag.channels.len();
    let plural = if channels == 1 { "" } else { "s" };
    format!("{name}: {channels} channel{plural}")
}

/// A level in dB, signed: `+3.0 dB`, `0.0 dB`, `-4.5 dB`.
fn format_db(db: f32) -> String {
    if db > 0.0 {
        format!("+{db:.1} dB")
    } else {
        format!("{db:.1} dB")
    }
}

/// The three lines under the loudness switch: what the source declared, or
/// that it declared nothing and what is assumed instead, what it becomes, and
/// the correction applied.
fn loudness_lines(source: Option<f64>, assumed: Option<f64>, gain: Option<f64>) -> Vec<String> {
    let em_dash = "—".to_owned();
    let source_line = match (source, assumed) {
        (None, Some(v)) => t("loudness.assumed").replace("{level}", &format!("{v:.0}")),
        (Some(v), _) => format!("source loudness: {v:.0} dBFS"),
        (None, None) => format!("source loudness: {em_dash} dBFS"),
    };
    let target = match (source.or(assumed), gain) {
        (Some(s), Some(g)) if g > 0.0 => format!("{:.0}", s + 20.0 * g.log10()),
        _ => em_dash.clone(),
    };
    let correction = match gain {
        Some(g) if g > 0.0 => format!("{g:.2} ({:.1} dB)", 20.0 * g.log10()),
        _ => em_dash,
    };
    vec![
        source_line,
        format!("target loudness: {target} dBFS"),
        format!("correction: {correction}"),
    ]
}

/// `linearToDb` with the web's floor: the reported gain in dB, -100 for
/// silence or nonsense. `None` is a gauge nothing has been reported to yet,
/// which the web leaves empty at "0.0 dB" rather than full at the floor.
fn reading_db(gain: Option<f64>) -> Option<f64> {
    gain.map(|g| {
        let db = if g > 0.0 { 20.0 * g.log10() } else { -100.0 };
        if db.is_finite() { db } else { -100.0 }
    })
}

/// A right-anchored bar: the correction grows leftwards from unity. It shares
/// the header with the summary (`flex: 1 1 auto; min-width: 60px`), so it
/// takes a share of what is left of the row rather than all of it.
fn drc_gauge(ui: &mut Ui, gain: Option<f64>) {
    let db = reading_db(gain);
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2((ui.available_width() * 0.35).clamp(60.0, 120.0), 6.0),
            egui::Sense::hover(),
        );
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, Color32::from_rgb(0x22, 0x22, 0x22));
        // `maxDelta`: the bar is full at 20 dB either way.
        if let Some(db) = db {
            let fraction = ((db.abs() / 20.0).min(1.0)) as f32;
            if fraction > 0.0 {
                let mut fill = rect;
                fill.set_left(rect.right() - rect.width() * fraction);
                painter.rect_filled(fill, 3.0, gauge_colour(db));
            }
        }
        let text = match db {
            None => "0.0 dB".to_owned(),
            Some(db) if db >= 0.0 => format!("+{db:.1} dB"),
            Some(db) => format!("{db:.1} dB"),
        };
        ui.label(
            RichText::new(text)
                .monospace()
                .size(theme::FONT_SIZE_SMALL)
                .color(theme::TEXT_MUTED),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::{dialogue_note, format_db, loudness_lines, reading_db};
    use crate::model::app_state::ChannelTag;

    #[test]
    fn the_dialogue_note_names_the_tag() {
        let mut tag = ChannelTag {
            kind: "dialogue".to_owned(),
            channels: vec![12, 13, 14],
            ..ChannelTag::default()
        };
        assert_eq!(dialogue_note(&tag), "Dialogue: 3 channels");
        tag.label = "Dialogue VF".to_owned();
        tag.language = "fr".to_owned();
        tag.channels.truncate(1);
        assert_eq!(dialogue_note(&tag), "Dialogue VF (fr): 1 channel");
        assert_eq!(format_db(3.0), "+3.0 dB");
        assert_eq!(format_db(0.0), "0.0 dB");
        assert_eq!(format_db(-4.5), "-4.5 dB");
    }

    /// An assumed level is never shown as one the source declared.
    #[test]
    fn the_loudness_lines_tell_an_assumed_level_from_a_declared_one() {
        let gain = Some(10f64.powf(-4.0 / 20.0));
        let declared = loudness_lines(Some(-27.0), None, gain);
        let assumed = loudness_lines(None, Some(-27.0), gain);
        assert_eq!(declared[0], "source loudness: -27 dBFS");
        assert_ne!(assumed[0], declared[0]);
        assert!(assumed[0].contains("-27 dBFS"), "{}", assumed[0]);
        assert_eq!(assumed[1..], declared[1..]);
        assert_eq!(assumed[1], "target loudness: -31 dBFS");
        let none = loudness_lines(None, None, Some(1.0));
        assert_eq!(none[0], "source loudness: — dBFS");
    }

    /// `linearToDb`: unity is 0 dB, half is -6 dB, silence and nonsense are
    /// the -100 dB floor, and a gauge nothing was reported to has no reading.
    #[test]
    fn the_gauge_reads_the_gain_in_db_with_the_webs_floor() {
        assert_eq!(reading_db(None), None);
        assert_eq!(reading_db(Some(1.0)), Some(0.0));
        assert!((reading_db(Some(0.5)).unwrap() + 6.02).abs() < 0.01);
        assert_eq!(reading_db(Some(0.0)), Some(-100.0));
        assert_eq!(reading_db(Some(f64::NAN)), Some(-100.0));
    }
}
