//! The Audio Output section (`#audioOutputSection`, `ui/audio-panel.js`,
//! `controls/audio.js`): the format line, the output backend, the device or
//! file destination, the channel mapping and the sample rate.
//!
//! Several of these controls share one batched configuration message
//! (`sendAudioConfig`), which the host resolves before sending; the resolver
//! is `host::audio_config`, copied verbatim from the Tauri host.

use egui::{RichText, Ui};

use crate::app::StudioSpike;
use crate::host::commands::audio;
use crate::i18n::{t, tf};
use crate::ui::section::Section;
use crate::ui::{theme, widgets};

/// `AUDIO_SAMPLE_RATE_PRESETS` (`state.js`).
const SAMPLE_RATE_PRESETS: &[u32] = &[0, 32000, 44100, 48000, 88200, 96000, 176400, 192000];

const FILE_FORMATS: &[(&str, &str)] = &[
    ("raw_f32", "audio.formatRawF32"),
    ("caf", "audio.formatCaf"),
];

impl StudioSpike {
    pub(crate) fn audio_output_section(&mut self, ui: &mut Ui) {
        let policy = crate::host::capabilities::ActionPolicy::of(&self.host);
        if !policy.audio_output {
            return;
        }
        let (audio, devices, ready, unroutable, mapping) = {
            let live = self.host.read();
            (
                live.app.audio.clone(),
                live.app.audio.audio_output_devices.clone(),
                policy.renderer_ready,
                live.app
                    .live_options
                    .output_channel_mapping_unroutable
                    .clone()
                    .unwrap_or_default(),
                live.option_str("output_channel_mapping")
                    .unwrap_or_else(|| "by_index".to_owned()),
            )
        };
        let file_backend = audio.audio_output_backend.as_deref() == Some("file");
        // What it sets commits through the drafts' guard: greyed out while
        // the renderer is busy, rather than refused once moved.
        let settled = self.commits_settled();
        Section::new("audioOutputSection", "section.audioOutput")
            .icon(&crate::ui::icons::SECTION_AUDIO_OUTPUT)
            .enabled(settled)
            .summary(summary(&audio, &devices, ready))
            .show(ui, |ui| {
                // The format line: what the engine actually opened.
                let rate = audio
                    .audio_sample_rate
                    .filter(|r| *r > 0)
                    .map(|r| format!("{r} Hz"))
                    .unwrap_or_else(|| "—".to_owned());
                let format = audio
                    .audio_sample_format
                    .clone()
                    .unwrap_or_else(|| "—".into());
                let mut line = tf(
                    "status.audioFormat",
                    &[("rate", &rate), ("format", &format)],
                );
                if let Some(host) = &audio.audio_output_host {
                    line.push_str(" • ");
                    line.push_str(&tf("status.outputHost", &[("host", host)]));
                }
                widgets::note(ui, &line);
                // Nothing is heard while this is up: said where it is seen.
                if let Some(error) = &audio.audio_error {
                    widgets::banner(ui, widgets::Severity::Error, error, None);
                }
                // The Essentials view keeps the destination: the device, or
                // the file rows while a file is what is being written, with
                // the backend select that leads back to a device.
                let advanced = self.advanced;
                // Not while a connection is being made: the settings go out
                // as one document, which would be refused then.
                let settled =
                    crate::host::commands::layout_io::DraftContext::fields_settled(&self.host);
                ui.add_enabled_ui(ready && settled, |ui| {
                    if advanced || file_backend {
                        self.output_backend_row(ui, file_backend);
                    }
                    if file_backend {
                        self.file_rows(ui, &audio);
                    } else {
                        // The choice of a named pipe is of the file rows.
                        self.audio_pipe_wanted = false;
                        self.device_row(ui, &audio, &devices, ready);
                    }
                    if advanced {
                        self.channel_mapping_row(ui, &mapping, &unroutable);
                        self.sample_rate_row(ui, audio.audio_sample_rate.unwrap_or(0));
                    }
                });
            });
    }

    fn output_backend_row(&mut self, ui: &mut Ui, file_backend: bool) {
        let current = if file_backend { "file" } else { "device" };
        let mut chosen = current.to_owned();
        widgets::label_row_help(
            ui,
            t("audio.outputBackend"),
            "help.audio.outputBackend",
            |ui| {
                widgets::bounded_combo(ui, 150.0, |ui, w| {
                    egui::ComboBox::from_id_salt("audio-output-backend")
                        .selected_text(t(if file_backend {
                            "audio.backendFile"
                        } else {
                            "audio.backendDevice"
                        }))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut chosen,
                                "device".to_owned(),
                                t("audio.backendDevice"),
                            );
                            ui.selectable_value(
                                &mut chosen,
                                "file".to_owned(),
                                t("audio.backendFile"),
                            );
                        })
                });
            },
        );
        if chosen != current {
            // Deliberately outside the batched config, like the web panel.
            self.commit_draft(|host| audio::control_audio_output_backend(host, chosen));
        }
    }

    fn device_row(
        &mut self,
        ui: &mut Ui,
        audio: &crate::model::app_state::RuntimeAudioState,
        devices: &[crate::model::app_state::OutputDeviceOption],
        ready: bool,
    ) {
        let current = audio.audio_output_device.clone().unwrap_or_default();
        let default_label = if ready {
            t("status.defaultOutputDevice")
        } else {
            "—"
        };
        let label_of = |value: &str| -> String {
            if value.is_empty() {
                return default_label.to_owned();
            }
            devices
                .iter()
                .find(|d| d.value == value)
                .map(|d| d.label.clone())
                .unwrap_or_else(|| value.to_owned())
        };
        let mut chosen = current.clone();
        widgets::label_row_help(
            ui,
            t("audio.outputDevice"),
            "help.audio.outputDevice",
            |ui| {
                if ui
                    .small_button("↺")
                    .on_hover_text(t("audio.refreshDevices"))
                    .clicked()
                {
                    audio::refresh_output_devices(&self.host);
                }
                // Device names are long (`alsa_output.usb-…iec958-stereo`): the
                // list is cut to its row and says the whole name on hover.
                widgets::bounded_combo(ui, 180.0, |ui, w| {
                    egui::ComboBox::from_id_salt("audio-output-device")
                        .selected_text(label_of(&current))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut chosen, String::new(), default_label);
                            for device in devices {
                                // By its value: a press on one released on
                                // the device that took its place is no
                                // click.
                                ui.push_id(&device.value, |ui| {
                                    ui.selectable_value(
                                        &mut chosen,
                                        device.value.clone(),
                                        &device.label,
                                    );
                                });
                            }
                        })
                })
                .response
                .on_hover_text(label_of(&current));
            },
        );
        // The audio settings go out as one document, made of the values
        // held: through the drafts' guard, like the fields.
        if chosen != current {
            self.commit_draft(|host| audio::set_output_device(host, chosen));
        }
    }

    fn file_rows(&mut self, ui: &mut Ui, audio: &crate::model::app_state::RuntimeAudioState) {
        let file = audio
            .audio_output_file
            .clone()
            .unwrap_or_else(|| "-".into());
        let reported = file != "-" && !file.is_empty();
        let mut named_pipe = named_pipe_shown(&file, &mut self.audio_pipe_wanted);
        if widgets::switch_row_help(
            ui,
            t("audio.namedPipe"),
            "help.audio.namedPipe",
            &mut named_pipe,
        ) {
            // Through the drafts' guard: the path remembered was typed for
            // the profile shown when the frame began, and the switch is
            // about the file shown then.
            if named_pipe {
                // Restore the path the switch remembered, if there is one.
                let path = self.audio_pipe_path.clone();
                // With no path to restore, nothing is sent: the field is
                // what was asked for, kept until a path is typed.
                let typed_next = path.is_empty();
                self.audio_pipe_wanted =
                    self.commit_draft(|host| audio::set_output_file(host, path)) && typed_next;
            } else if self.commit_draft(|host| audio::set_output_file(host, "-".to_owned())) {
                self.audio_pipe_wanted = false;
                if reported {
                    self.audio_pipe_path = file.clone();
                }
            }
        }
        if named_pipe {
            let path =
                widgets::label_row_help(ui, t("audio.outputFile"), "help.audio.outputFile", |ui| {
                    self.output_path_edit.show(
                        ui,
                        "output-file",
                        if file == "-" { "" } else { &file },
                        "/path/to/fifo",
                        180.0,
                        true,
                    )
                });
            if let Some(path) = path {
                let (remembered, wanted) = pipe_after_commit(&path);
                // A cleared field is no file: said to the renderer as the
                // standard output, or its next report would bring the path
                // back.
                let sent = if remembered.is_empty() {
                    "-".to_owned()
                } else {
                    path
                };
                if self.commit_draft(|host| audio::set_output_file(host, sent)) {
                    // A path committed: from here the renderer's own
                    // report says whether there is a file. A cleared one
                    // is sent as `-`, and the field stays asked for.
                    self.audio_pipe_wanted = wanted;
                    self.audio_pipe_path = remembered;
                }
            }
        }
        let current = audio
            .audio_output_file_format
            .clone()
            .filter(|f| FILE_FORMATS.iter().any(|(id, _)| id == f))
            .unwrap_or_else(|| "raw_f32".to_owned());
        let mut chosen = current.clone();
        widgets::label_row_help(
            ui,
            t("audio.outputFileFormat"),
            "help.audio.outputFileFormat",
            |ui| {
                widgets::bounded_combo(ui, 150.0, |ui, w| {
                    egui::ComboBox::from_id_salt("audio-file-format")
                        .selected_text(t(FILE_FORMATS
                            .iter()
                            .find(|(id, _)| *id == current)
                            .map(|(_, key)| *key)
                            .unwrap_or("audio.formatRawF32")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, key) in FILE_FORMATS {
                                ui.selectable_value(&mut chosen, (*id).to_owned(), t(key));
                            }
                        })
                });
            },
        );
        if chosen != current {
            self.commit_draft(|host| audio::control_audio_output_file_format(host, chosen));
        }
    }

    fn channel_mapping_row(&mut self, ui: &mut Ui, mapping: &str, unroutable: &[String]) {
        widgets::label_row_help(
            ui,
            t("audio.channelMapping"),
            "help.audio.channelMapping",
            |ui| {
                if let Some(picked) = widgets::toggle_buttons(
                    ui,
                    &mapping.to_owned(),
                    &[
                        ("by_index".to_owned(), t("audio.channelMapping.byIndex")),
                        ("by_name".to_owned(), t("audio.channelMapping.byName")),
                    ],
                ) {
                    self.set_option("output_channel_mapping", serde_json::json!(picked));
                }
            },
        );
        // Speakers the renderer could not place by name are a real routing
        // hole, so the warning stays visible while it lasts.
        if mapping == "by_name" && !unroutable.is_empty() {
            ui.label(
                RichText::new(format!(
                    "{} {}",
                    t("audio.channelMapping.warning"),
                    unroutable.join(", ")
                ))
                .size(theme::FONT_SIZE_SMALL)
                .color(theme::WARN),
            );
        }
    }

    /// The rate is a text field with a menu of presets beside it, not a plain
    /// select: a device may run at a rate nobody thought to list, and the
    /// renderer accepts any of them. The presets are a shortcut, not the set.
    /// The rate the output is opened at; unset follows each stream.
    fn sample_rate_row(&mut self, ui: &mut Ui, current: u32) {
        let mut apply: Option<u32> = None;
        let mut typed: Option<String> = None;
        widgets::label_row_help(ui, t("audio.sampleRate"), "help.audio.sampleRate", |ui| {
            // A preset picks a value *and* applies it, as the web's menu
            // does.
            egui::ComboBox::from_id_salt("audio-sample-rate")
                .selected_text("▾")
                .width(34.0)
                .show_ui(ui, |ui| {
                    for rate in SAMPLE_RATE_PRESETS {
                        if ui
                            .selectable_label(*rate == current, rate_label(*rate))
                            .clicked()
                        {
                            apply = Some(*rate);
                        }
                    }
                });
            // A draft like the other text fields (its text is of the
            // session and profile it was typed under), that only Enter
            // applies: left, it shows the renderer's answer again, so an
            // abandoned edit does not linger as a claim. Enter on a rate
            // nobody changed applies nothing.
            typed = self.sample_rate_edit.show_enter_only(
                ui,
                "sample-rate-edit",
                &current.to_string(),
                90.0,
                egui::FontId::proportional(theme::FONT_SIZE),
            );
        });
        if let Some(rate) = apply {
            self.commit_draft(|host| audio::set_sample_rate(host, rate));
        } else if let Some(typed) = typed {
            let rate = typed.trim().parse::<u32>().unwrap_or(0);
            self.commit_draft(|host| audio::set_sample_rate(host, rate));
        }
    }
}

/// `Native (0)` for the zero preset, `48000 Hz` otherwise.
fn rate_label(rate: u32) -> String {
    if rate == 0 {
        t("status.nativeRate").to_owned()
    } else {
        format!("{rate} Hz")
    }
}

/// The collapsed header's line: device, rate, format, plus any error.
fn summary(
    audio: &crate::model::app_state::RuntimeAudioState,
    devices: &[crate::model::app_state::OutputDeviceOption],
    ready: bool,
) -> String {
    let value = audio
        .audio_output_device_effective
        .clone()
        .or_else(|| audio.audio_output_device.clone())
        .unwrap_or_default();
    let device = if value.is_empty() {
        if ready {
            t("status.defaultOutputDevice").to_owned()
        } else {
            "—".to_owned()
        }
    } else {
        devices
            .iter()
            .find(|d| d.value == value)
            .map(|d| d.label.clone())
            .unwrap_or(value)
    };
    let rate = audio
        .audio_sample_rate
        .filter(|r| *r > 0)
        .map(|r| format!("{r} Hz"))
        .unwrap_or_else(|| "—".to_owned());
    let format = audio
        .audio_sample_format
        .clone()
        .unwrap_or_else(|| "—".to_owned());
    let mut summary = tf(
        "audio.summary",
        &[("device", &device), ("rate", &rate), ("format", &format)],
    );
    // The host, so a WASAPI fallback shows without opening the section.
    if let Some(host) = &audio.audio_output_host {
        summary.push_str(" • ");
        summary.push_str(host);
    }
    if let Some(error) = &audio.audio_error {
        summary.push_str(&format!(" • Error: {error}"));
    }
    summary
}

/// Whether the named-pipe switch shows on, for the renderer's `file` report
/// (`-` for none: a field it left out or stated as null reads as that) and
/// the choice made here (`wanted`: switched on with no path yet).
///
/// A renderer that has no file says so again at any moment (an echo of
/// another setting, which states `outputFile: null`): the choice made here is
/// not closed by it while its path is being typed. Once the renderer has a
/// file, its report is what the switch shows, also when the file goes away
/// later.
fn named_pipe_shown(file: &str, wanted: &mut bool) -> bool {
    if file != "-" && !file.is_empty() {
        *wanted = false;
    }
    file != "-" || *wanted
}

#[cfg(test)]
mod named_pipe_tests {
    use super::named_pipe_shown;
    use crate::model::app_state::AppState;
    use crate::osc::apply::apply_audio_domain_state;

    fn file(state: &AppState) -> String {
        state
            .audio
            .audio_output_file
            .clone()
            .unwrap_or_else(|| "-".into())
    }

    /// The switch turned on with no path: an echo that states no file, by
    /// an explicit `null` or by `-`, does not close the field being typed
    /// into; a file the renderer reports takes over, and its going away
    /// later closes the switch.
    #[test]
    fn an_echo_of_no_file_keeps_the_field_asked_for() {
        let mut state = AppState::default();
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputFile": null}"#
        ));
        let mut wanted = false;
        assert!(!named_pipe_shown(&file(&state), &mut wanted));
        wanted = true;
        for echo in [
            r#"{"outputFile": null, "sampleRate": 48000}"#,
            r#"{"outputFile": "-"}"#,
            r#"{"sampleRate": 44100}"#,
        ] {
            assert!(apply_audio_domain_state(&mut state, echo), "{echo}");
            assert!(named_pipe_shown(&file(&state), &mut wanted), "{echo}");
            assert!(wanted, "{echo}");
        }
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputFile": "/a.fifo"}"#
        ));
        assert!(named_pipe_shown(&file(&state), &mut wanted));
        assert!(!wanted);
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputFile": null}"#
        ));
        assert!(!named_pipe_shown(&file(&state), &mut wanted));
    }
}

/// What a path committed in the named pipe's field leaves for the switch:
/// the path it restores when turned on again, and whether the field stays
/// asked for with no file reported. Only a pipe's path is remembered: an
/// empty field forgets the one before it, and `-` is the standard output,
/// which the switch must not send again as a pipe.
fn pipe_after_commit(path: &str) -> (String, bool) {
    match path.trim() {
        "" => (String::new(), true),
        "-" => (String::new(), false),
        _ => (path.to_owned(), false),
    }
}

#[cfg(test)]
mod pipe_commit_tests {
    use super::pipe_after_commit;

    /// The switch restores a pipe's path only: clearing the field forgets
    /// the path committed before, and the standard output is not one.
    #[test]
    fn only_a_pipe_path_is_remembered_for_the_switch() {
        assert_eq!(pipe_after_commit("/new-fifo"), ("/new-fifo".into(), false));
        assert_eq!(pipe_after_commit(""), (String::new(), true));
        assert_eq!(pipe_after_commit("  "), (String::new(), true));
        assert_eq!(pipe_after_commit("-"), (String::new(), false));
        assert_eq!(pipe_after_commit(" - "), (String::new(), false));
    }
}
