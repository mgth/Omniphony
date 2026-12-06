//! The Audio Input panel (`ui/input-panel.js`, `controls/input.js`): how the
//! renderer is fed — through the decoder bridge's pipe, or from a PipeWire
//! node — and the Apply that makes a change take.
//!
//! The renderer's sink runs on the renderer's own clock and takes whatever
//! the application sends: there is no clock, layout or format to choose.

use egui::Ui;

use crate::app::StudioSpike;
use crate::host::commands::bridges::{self, Action, RowStatus};
use crate::host::commands::input;
use crate::i18n::{t, tf};
use crate::ui::group::Group;
use crate::ui::section::Section;
use crate::ui::text_draft::TextDraft;
use crate::ui::{theme, widgets};

#[derive(Default)]
pub(crate) struct InputEdits {
    bridge: TextDraft,
    pipe: TextDraft,
    node: TextDraft,
    description: TextDraft,
}

impl InputEdits {
    /// Drop what was typed and not committed (another session or profile).
    pub(crate) fn discard(&mut self) {
        for draft in [
            &mut self.bridge,
            &mut self.pipe,
            &mut self.node,
            &mut self.description,
        ] {
            draft.discard();
        }
    }
}

const MODES: &[(&str, &str)] = &[
    ("pipe_bridge", "input.mode.pipe_bridge"),
    ("pipewire", "input.mode.pipewire"),
];

impl StudioSpike {
    pub(crate) fn audio_input_section(&mut self, ui: &mut Ui) {
        let policy = crate::host::capabilities::ActionPolicy::of(&self.host);
        let bridges = bridges::Snapshot::read(&self.host);
        let (mode, active, pipe, error, node, description, pending) = {
            let live = self.host.read();
            (
                live.app
                    .input_mode
                    .clone()
                    .unwrap_or_else(|| "pipe_bridge".to_owned()),
                live.app.input_active_mode.clone(),
                live.app.orender_input_pipe.clone().unwrap_or_default(),
                live.app.input_error.clone(),
                live.app.live_input.node.clone().unwrap_or_default(),
                live.app.live_input.description.clone().unwrap_or_default(),
                live.app.input_apply_pending.unwrap_or(0) != 0,
            )
        };
        // The carrier sink: whether this engine has one to offer, the
        // channels of the one asked for, and of the one that runs.
        let carrier_offered = input::carrier_sink_offered(&self.host);
        let carrier = input::carrier_channels(&self.host);
        let running_carrier = input::running_carrier_channels(&self.host);
        let pipewire = mode == "pipewire";
        let summary = tf(
            if pipewire {
                "input.summary.rendererClock"
            } else {
                "input.summary.bridge"
            },
            &[
                ("requested", mode_label(&mode)),
                ("active", mode_label(active.as_deref().unwrap_or(""))),
            ],
        );
        // What it sets commits through the drafts' guard: greyed out while
        // the renderer is busy, rather than refused once moved.
        let settled = self.commits_settled();
        Section::new("audioInputSection", "section.audioInput")
            .icon(&crate::ui::icons::SECTION_AUDIO_INPUT)
            .enabled(settled)
            .info("input")
            .summary(summary)
            .show(ui, |ui| {
                // Status: what was asked for, what is running, and whether a
                // change is still waiting for its Apply.
                let mut status = tf(
                    "input.status.bridge",
                    &[
                        ("requested", mode_label(&mode)),
                        ("active", mode_label(active.as_deref().unwrap_or(""))),
                        (
                            "pipe",
                            if pipe.is_empty() {
                                "—"
                            } else {
                                pipe.as_str()
                            },
                        ),
                        (
                            "sync",
                            if pending {
                                t("input.sync.pending")
                            } else {
                                t("input.sync.synced")
                            },
                        ),
                    ],
                );
                if let Some(channels) = running_carrier {
                    status.push_str(&tf(
                        "input.status.carrier",
                        &[("channels", &channels.to_string())],
                    ));
                }
                if let Some(error) = &error {
                    status.push_str(&tf("input.status.error", &[("error", error)]));
                }
                widgets::note(ui, &status);

                // The bridges are exempt from the connection lock: they are
                // how a missing bridge gets fixed.
                match &bridges.list {
                    Some(list) => self.bridge_list_group(ui, list, bridges.local),
                    // An engine that publishes no list: its single path.
                    None => {
                        // Typed where it can be committed (see the bridge
                        // list's own field).
                        let settled =
                            crate::host::commands::layout_io::DraftContext::fields_settled(
                                &self.host,
                            );
                        let path = text_row_when(
                            settled,
                            ui,
                            "bridge-path",
                            t("input.bridgeBinary"),
                            "help.input.bridge",
                            &mut self.input_edits.bridge,
                            &bridges.single_path,
                            t("input.autoDetect"),
                        );
                        if let Some(path) = path {
                            // For an engine that still publishes no list.
                            self.commit_draft(|host| {
                                bridges::set_single_path(host, path);
                            });
                        }
                    }
                }

                if !policy.input {
                    return;
                }
                // Not while a connection is being made: a document sent then
                // would be refused (`DraftContext::commit`).
                let settled =
                    crate::host::commands::layout_io::DraftContext::fields_settled(&self.host);
                ui.add_enabled_ui(policy.renderer_ready && settled, |ui| {
                    let mut chosen = mode.clone();
                    widgets::label_row_help(ui, t("input.mode"), "help.input.mode", |ui| {
                        widgets::bounded_combo(ui, 150.0, |ui, w| {
                            egui::ComboBox::from_id_salt("input-mode")
                                .selected_text(mode_label(&mode))
                                .width(w)
                                .truncate()
                                .show_ui(ui, |ui| {
                                    for (id, key) in MODES {
                                        ui.selectable_value(&mut chosen, (*id).to_owned(), t(key));
                                    }
                                })
                        });
                    });
                    // The input settings go out as one document, made of the
                    // values held: through the drafts' guard, so that they
                    // are not sent to another session or profile than the
                    // one they were shown for. (Between another profile's
                    // announcement and its values they are still the old
                    // profile's: #922.)
                    if chosen != mode {
                        self.commit_draft(|host| input::set_input_mode(host, chosen));
                    }

                    // The fields of the mode chosen, in a group of their own
                    // (`#inputLiveFields` / `#inputBridgeFields`).
                    if pipewire {
                        Group::new(t("input.liveSource")).show(ui, |ui| {
                            if let Some(node) = text_row(
                                ui,
                                "input-node",
                                t("input.node"),
                                "help.input.node",
                                &mut self.input_edits.node,
                                &node,
                                "omniphony",
                            ) {
                                self.commit_draft(|host| input::set_live_input_node(host, node));
                            }
                            if let Some(description) = text_row(
                                ui,
                                "input-description",
                                t("input.description"),
                                "help.input.description",
                                &mut self.input_edits.description,
                                &description,
                                "Omniphony Bridge Input",
                            ) {
                                self.commit_draft(|host| {
                                    input::set_live_input_description(host, description)
                                });
                            }
                            // A carrier sink: its switch, then the channels
                            // it gates.
                            if carrier_offered {
                                let mut on = carrier.is_some();
                                if widgets::switch_row_help(
                                    ui,
                                    t("input.carrierSink"),
                                    "help.input.carrierChannels",
                                    &mut on,
                                ) {
                                    let channels = on.then_some(input::DEFAULT_CARRIER_CHANNELS);
                                    self.commit_draft(|host| {
                                        input::set_carrier_channels(host, channels)
                                    });
                                }
                                if let Some(mut channels) = carrier {
                                    widgets::label_row(ui, t("input.carrierChannels"), |ui| {
                                        let field = egui::DragValue::new(&mut channels)
                                            .speed(0.1)
                                            .range(input::CARRIER_CHANNELS);
                                        if widgets::number_field(ui, widgets::FIELD_WIDTH, field)
                                            .changed()
                                        {
                                            self.commit_draft(|host| {
                                                input::set_carrier_channels(host, Some(channels))
                                            });
                                        }
                                    });
                                }
                            }
                        });
                    } else {
                        Group::new(t("input.bridgeInput")).show(ui, |ui| {
                            if let Some(path) = text_row(
                                ui,
                                "input-pipe",
                                t("input.pipe"),
                                "help.input.pipe",
                                &mut self.input_edits.pipe,
                                &pipe,
                                t("input.autoDetect"),
                            ) {
                                self.commit_draft(|host| input::set_orender_input_pipe(host, path));
                            }
                        });
                    }

                    let label = if pending {
                        t("input.applyPending")
                    } else {
                        t("input.apply")
                    };
                    if ui.button(label).clicked() {
                        self.commit_draft(input::apply_input);
                    }
                });
                // Values staged some other way (another client, a script)
                // and still waiting: the schema-driven Apply of the group.
                self.staged_apply_row(ui, "live_input");
            });
    }
}

impl StudioSpike {
    /// The decoder bridges, in load order: each with its families or why it
    /// failed, moved, removed, or added with the file picker (a renderer on
    /// this machine) or by its path (one on another). With none asked for,
    /// what auto-discovery loaded, read-only. The bridge decoding the
    /// stream is outlined and tagged (`bridges::decoding_bridge`). An edit is
    /// unsaved: Apply restarts on it, Save keeps it
    /// (docs/persistence-policy.md).
    fn bridge_list_group(&mut self, ui: &mut Ui, list: &bridges::BridgeList, local: bool) {
        let mut action = None;
        let mut browse = false;
        // The whole list is sent, made of the one shown: not edited while a
        // connection is being made, when it would be refused.
        let settled = crate::host::commands::layout_io::DraftContext::fields_settled(&self.host);
        let can_pick = self.frame_picker_opens(true);
        let mut group = Group::new(t("input.bridges")).help("help.input.bridges");
        if list.restart_pending {
            group = group.status(t("input.bridges.pending"), theme::WARN);
        }
        group
            .actions(|ui| {
                // The file chosen is appended to the list shown: not while
                // a connection is being made, when it would be refused.
                browse = ui
                    .add_enabled(can_pick, egui::Button::new(t("input.bridges.add")))
                    .on_hover_text(t("input.bridges.addTitle"))
                    .on_disabled_hover_text(if !local {
                        t("input.bridges.addRemote")
                    } else if !settled {
                        t("input.bridges.addConnecting")
                    } else {
                        ""
                    })
                    .clicked();
            })
            .show(ui, |ui| {
                if list.is_auto() {
                    widgets::note(
                        ui,
                        if list.rows.is_empty() {
                            t("input.bridges.autoNone")
                        } else {
                            t("input.bridges.auto")
                        },
                    );
                }
                let last = list.requested.len().saturating_sub(1);
                for row in &list.rows {
                    let (detail, colour) = row_detail(row, list.is_auto());
                    let mark = row.decoding.then(|| t("input.bridges.decoding"));
                    widgets::list_entry(
                        ui,
                        row.file_name(),
                        &row.path,
                        &detail,
                        colour,
                        mark,
                        |ui| {
                            let Some(index) = row.position else {
                                return;
                            };
                            // A press belongs to the row of the list it
                            // was made in: released after the list changed
                            // (this row replaced, or the one a move would
                            // change places with), it is no click.
                            ui.push_id((&list.requested, index), |ui| {
                                // Right to left: remove, then down, then up.
                                if ui
                                    .add_enabled(settled, egui::Button::new("✕"))
                                    .on_hover_text(t("input.bridges.remove"))
                                    .clicked()
                                {
                                    action = Some((Action::Remove(index), true));
                                }
                                if ui
                                    .add_enabled(settled && index < last, egui::Button::new("⏷"))
                                    .on_hover_text(t("input.bridges.down"))
                                    .clicked()
                                {
                                    action = Some((
                                        Action::Move {
                                            from: index,
                                            to: index + 1,
                                        },
                                        true,
                                    ));
                                }
                                if ui
                                    .add_enabled(settled && index > 0, egui::Button::new("⏶"))
                                    .on_hover_text(t("input.bridges.up"))
                                    .clicked()
                                {
                                    action = Some((
                                        Action::Move {
                                            from: index,
                                            to: index - 1,
                                        },
                                        true,
                                    ));
                                }
                            });
                        },
                    );
                }
                // A typed path: the picker's file is the Studio machine's,
                // which is not the renderer's when it runs elsewhere.
                let added = text_row_when(
                    settled,
                    ui,
                    "bridge-add",
                    t("input.bridges.addPath"),
                    "help.input.bridgesAddPath",
                    &mut self.input_edits.bridge,
                    "",
                    t("input.bridges.pathHint"),
                );
                if let Some(path) = added {
                    self.input_edits.bridge.committed_an_action();
                    action = Some((Action::Add(path), false));
                }
                widgets::note(ui, t("input.bridges.applyNote"));
            });
        // The whole list is sent, made of the one shown: a typed path, a
        // row removed or moved are of the session, profile and values they
        // were chosen from.
        // A row's edit is for the list the rows were drawn from: its
        // indices name other bridges in any other.
        if let Some((action, of_rows)) = action {
            self.commit_draft(|host| {
                if of_rows {
                    bridges::apply_to_shown(host, action, &list.requested);
                } else {
                    bridges::apply(host, action);
                }
            });
        }
        if browse {
            self.pick_files(
                ui.ctx(),
                crate::ui::file_dialogs::Purpose::Bridge,
                &[std::env::consts::DLL_EXTENSION.to_owned()],
            );
        }
    }
}

/// What a row says under its name, and in which colour.
fn row_detail(row: &bridges::Row, auto: bool) -> (String, egui::Color32) {
    match &row.status {
        RowStatus::Loaded { families } => {
            let families = if families.is_empty() {
                "—".to_owned()
            } else {
                families.join(", ")
            };
            if row.position.is_none() && !auto {
                // Taken out of the list, still loaded until the restart.
                (
                    tf("input.bridges.removed", &[("families", &families)]),
                    theme::TEXT_MUTED,
                )
            } else {
                (
                    tf("input.bridges.loaded", &[("families", &families)]),
                    theme::OK,
                )
            }
        }
        RowStatus::Failed { error } => (
            // One line: the row keeps its height, the hover has it whole.
            tf(
                "input.bridges.failed",
                &[("error", &error.trim().replace('\n', " "))],
            ),
            theme::ERROR,
        ),
        RowStatus::NotLoaded => (t("input.bridges.notLoaded").to_owned(), theme::WARN),
    }
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "pipewire" => t("input.mode.pipewire"),
        "pipe_bridge" => t("input.mode.pipe_bridge"),
        _ => "—",
    }
}

/// Label plus a persistent text draft; paths can be empty to select auto.
fn text_row(
    ui: &mut Ui,
    key: &str,
    label: &str,
    help: &str,
    draft: &mut TextDraft,
    source: &str,
    hint: &str,
) -> Option<String> {
    text_row_when(true, ui, key, label, help, draft, source, hint)
}

/// The same, its field disabled unless `enabled` (the label and its help
/// stay as they are): a field whose commit would be refused is not typed
/// into.
#[allow(clippy::too_many_arguments)]
fn text_row_when(
    enabled: bool,
    ui: &mut Ui,
    key: &str,
    label: &str,
    help: &str,
    draft: &mut TextDraft,
    source: &str,
    hint: &str,
) -> Option<String> {
    widgets::label_row_help(ui, label, help, |ui| {
        ui.add_enabled_ui(enabled, |ui| draft.show(ui, key, source, hint, 170.0, true))
            .inner
    })
}
