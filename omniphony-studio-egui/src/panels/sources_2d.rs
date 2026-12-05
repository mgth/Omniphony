//! Fixed-channel sources (`#twoDSourcesPanelRoot`, `controls/audio.js`): what
//! Omniphony does with a channel-based stream — where the rear channels go,
//! whether height objects are synthesised, and whether a phantom centre is
//! extracted.
//!
//! Every control here is a declared live option, so the panel sends
//! `/omniphony/control/option` and the renderer validates against its own
//! registry. The generator and phantom parameters come from the listings the
//! renderer publishes — the plugin format the backends use — and are drawn by
//! the same generated form as the backend parameters.

use egui::Ui;

use crate::app::StudioSpike;
use crate::host::channels::{
    Family, LayoutSource, ModeSource, PlacementMode, families, family_label, family_placement,
    playing_family,
};
use crate::host::commands::engine;
use crate::i18n::t;
use crate::panels::renderer::ParamTarget;
use crate::ui::group::Group;
use crate::ui::section::Section;
use crate::ui::widgets;

/// `PROCESSING_REASON_KEYS`: why a synthesis stage is or is not running.
fn reason_text(reason: &str) -> &'static str {
    match reason {
        "active" => t("twoDSources.status.active"),
        "off" => t("twoDSources.status.off"),
        "master_off" => t("twoDSources.status.masterOff"),
        "object_stream" => t("twoDSources.status.objectStream"),
        "input_has_height" => t("twoDSources.status.inputHasHeight"),
        "output_has_no_height" => t("twoDSources.status.outputHasNoHeight"),
        "insufficient_channels" => t("twoDSources.status.insufficientChannels"),
        _ => t("twoDSources.status.noStream"),
    }
}

impl StudioSpike {
    pub(crate) fn sources_2d_section(&mut self, ui: &mut Ui) {
        let (placement, synthetic, generator, phantom, processing, generators, phantom_listing) = {
            let live = self.host.read();
            (
                live.option_str("surround_placement")
                    .unwrap_or_else(|| "side".to_owned()),
                live.option_bool("synthetic_objects_enabled")
                    .unwrap_or(false),
                live.option_str("object_generator_id").unwrap_or_default(),
                live.option_str("phantom_extract_mode")
                    .unwrap_or_else(|| "off".to_owned()),
                live.app.live_options.fixed_channel_processing.clone(),
                live.object_generator_listings.clone(),
                live.phantom_listing.clone(),
            )
        };
        let summary = format!(
            "{} · {}",
            if placement == "back" {
                t("twoDSources.surroundBack")
            } else {
                t("twoDSources.surroundSide")
            },
            if synthetic {
                t("twoDSources.summary.syntheticEnabled")
            } else {
                t("twoDSources.summary.fixedOnly")
            }
        );
        // What it sets commits through the drafts' guard: greyed out while
        // the renderer is busy, rather than refused once moved.
        let settled = self.commits_settled();
        Section::new("twoDSourcesSection", "section.twoDSources")
            .icon(&crate::ui::icons::SECTION_SOURCES_2D)
            .enabled(settled)
            .help("help.twoDSources")
            .summary(summary)
            .show(ui, |ui| {
                // What the renderer is doing with the current stream.
                let stream = processing
                    .as_ref()
                    .and_then(|p| p.get("stream"))
                    .and_then(|v| v.as_str());
                widgets::note(
                    ui,
                    match stream {
                        Some("fixed") => t("twoDSources.stream.fixed"),
                        Some("objects") => t("twoDSources.stream.objects"),
                        _ => t("twoDSources.stream.idle"),
                    },
                );

                widgets::label_row_help(
                    ui,
                    t("twoDSources.surroundLabel"),
                    "help.twoDSources.surroundPlacement",
                    |ui| {
                        if let Some(picked) = widgets::toggle_buttons(
                            ui,
                            &placement,
                            &[
                                ("side".to_owned(), t("twoDSources.surroundSide")),
                                ("back".to_owned(), t("twoDSources.surroundBack")),
                            ],
                        ) {
                            self.set_option("surround_placement", serde_json::json!(picked));
                        }
                    },
                );

                let mut on = synthetic;
                if widgets::switch_row_help(
                    ui,
                    t("twoDSources.syntheticObjectsLabel"),
                    "help.syntheticObjects",
                    &mut on,
                ) {
                    self.set_option("synthetic_objects_enabled", serde_json::json!(on));
                }
                widgets::note(
                    ui,
                    if synthetic {
                        t("twoDSources.syntheticConfigured")
                    } else {
                        t("twoDSources.fixedOnly")
                    },
                );

                // Height generator, then phantom extraction: each a group
                // with its choice in the bar and, in the inset, why it is or
                // is not running and the parameters it declares.
                let height_reason = effective_reason(
                    &generator != "none" && !generator.is_empty(),
                    synthetic,
                    processing.as_ref(),
                    "height",
                );
                self.generator_group(ui, &generator, generators.as_ref(), &height_reason);
                let phantom_reason =
                    effective_reason(phantom != "off", synthetic, processing.as_ref(), "phantom");
                self.phantom_group(ui, &phantom, phantom_listing.as_ref(), &phantom_reason);

                // Where the fixed channels go, per source family. The editor
                // for one channel opens from the objects list.
                self.placement_group(ui);
            });
    }

    /// The placement policy of the family being edited: the family tabs, the
    /// mode, what the family resolves to, and the way back to the generic
    /// entries. Picking Manual seeds the family's entries with the poses it
    /// renders right now, so nothing jumps.
    fn placement_group(&mut self, ui: &mut Ui) {
        let (family, placement, tabs) = {
            let live = self.host.read();
            let family = live.editing_family;
            let playing = playing_family(&live.app);
            // The renderer's families, named as it names them; the one it is
            // playing is marked.
            let tabs: Vec<(Family, String, bool)> = families(&live.app)
                .into_iter()
                .map(|f| (f, family_label(&live.app, f), playing == Some(f)))
                .collect();
            (family, family_placement(&live.app, family), tabs)
        };
        let mode_name = t(placement.effective_mode.i18n_key());
        Group::new(t("placement.title"))
            .help("help.placement")
            .show(ui, |ui| {
                let options: Vec<(Family, &str, bool)> = tabs
                    .iter()
                    .map(|(f, label, playing)| (*f, label.as_str(), *playing))
                    .collect();
                if let Some(picked) = widgets::wrapping_tab_bar(ui, &family, &options) {
                    engine::select_placement_family(&self.host, picked);
                }

                // The mode: the family's own, or inherited (every family but
                // the generic one can leave the choice to it).
                let current = placement.own_mode;
                let mut choices: Vec<(Option<PlacementMode>, &str)> = Vec::new();
                if !family.is_generic() {
                    choices.push((None, t("placement.mode.inherit")));
                }
                for mode in PlacementMode::ALL {
                    choices.push((Some(mode), t(mode.i18n_key())));
                }
                widgets::label_row_help(ui, t("placement.mode"), "help.placement.mode", |ui| {
                    if let Some(picked) = widgets::toggle_buttons(ui, &current, &choices) {
                        match picked {
                            Some(PlacementMode::Manual) => {
                                engine::switch_placement_to_manual(&self.host, family)
                            }
                            other => engine::set_placement_mode(&self.host, family, other),
                        }
                    }
                });
                let why = match placement.mode_source {
                    ModeSource::Own => None,
                    ModeSource::Generic => Some(t("placement.inherited")),
                    ModeSource::Headphones => Some(t("placement.headphonesDefault")),
                    ModeSource::Family => Some(t("placement.builtin")),
                };
                if let Some(text) = why {
                    widgets::note(ui, &text.replace("{mode}", mode_name));
                }
                widgets::note(
                    ui,
                    match placement.layout_source {
                        LayoutSource::Own => t("placement.layout.own"),
                        LayoutSource::Generic => t("placement.layout.generic"),
                        LayoutSource::None => t("placement.layout.none"),
                    },
                );

                // Back to the generic entries — or, for the generic family,
                // to the defaults. Aligned to the top of what is left, not its
                // middle: centred, the button hung halfway down the empty
                // panel.
                if placement.layout_source == LayoutSource::Own {
                    ui.add_space(4.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        let label = if family.is_generic() {
                            t("virtualBed.reset")
                        } else {
                            t("placement.useGeneric")
                        };
                        if ui
                            .add_enabled(self.commits_settled(), egui::Button::new(label))
                            .clicked()
                        {
                            self.placement_reset_confirm = Some(family);
                        }
                    });
                }
            });
    }

    fn generator_group(
        &mut self,
        ui: &mut Ui,
        current: &str,
        schema: Option<&serde_json::Value>,
        reason: &str,
    ) {
        let options = generator_options(schema);
        let current = if current.is_empty() {
            "none".to_owned()
        } else {
            current.to_owned()
        };
        let mut chosen = current.clone();
        Group::new(t("twoDSources.objectGeneratorLabel"))
            .help("help.objectGenerator")
            .actions(|ui| {
                widgets::bounded_combo(ui, 160.0, |ui, w| {
                    egui::ComboBox::from_id_salt("object-generator")
                        .selected_text(
                            options
                                .iter()
                                .find(|(id, _)| *id == current)
                                .map(|(_, label)| label.clone())
                                .unwrap_or_else(|| current.clone()),
                        )
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, label) in &options {
                                widgets::option_value(ui, &mut chosen, id, label);
                            }
                        })
                });
            })
            .show(ui, |ui| {
                // `objectGeneratorNoHeightNote`: only while the generator is
                // chosen and not running. "Off" would repeat the select, and
                // "active" is what choosing it meant.
                if reason != "off" && reason != "active" {
                    widgets::note(ui, reason_text(reason));
                }
                if let Some(schema) = schema {
                    self.generator_params(ui, &current, schema);
                }
            });
        if chosen != current {
            let id = if chosen == "none" { "" } else { &chosen };
            // The choice of the renderer and profile shown, not of one a
            // reconnection is replacing.
            self.commit_draft(|host| crate::host::commands::engine::set_object_generator(host, id));
        }
    }

    fn phantom_group(
        &mut self,
        ui: &mut Ui,
        current: &str,
        listing: Option<&serde_json::Value>,
        reason: &str,
    ) {
        let options = [
            ("off", "twoDSources.phantomOff"),
            ("broadband", "twoDSources.phantomBroadband"),
            ("spectral", "twoDSources.phantomSpectral"),
        ];
        let mut chosen = current.to_owned();
        Group::new(t("twoDSources.phantomLabel"))
            .help("help.phantomExtract")
            .actions(|ui| {
                widgets::bounded_combo(ui, 160.0, |ui, w| {
                    egui::ComboBox::from_id_salt("phantom-extract")
                        .selected_text(t(options
                            .iter()
                            .find(|(id, _)| *id == current)
                            .map(|(_, key)| *key)
                            .unwrap_or("twoDSources.phantomOff")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, key) in options {
                                ui.selectable_value(&mut chosen, id.to_owned(), t(key));
                            }
                        })
                });
            })
            .show(ui, |ui| {
                widgets::note(ui, reason_text(reason));
                if current != "off"
                    && let Some(listing) = listing
                {
                    self.phantom_params(ui, listing, current == "spectral");
                }
            });
        if chosen != current {
            self.set_option("phantom_extract_mode", serde_json::json!(chosen));
        }
    }

    /// The active generator's declared parameters, from its listing.
    fn generator_params(&mut self, ui: &mut Ui, generator: &str, listings: &serde_json::Value) {
        let Some(params) = listings
            .as_array()
            .and_then(|list| {
                list.iter()
                    .find(|g| g.get("id").and_then(|v| v.as_str()) == Some(generator))
            })
            .and_then(|g| g.get("params"))
            .and_then(|p| p.as_array())
        else {
            return;
        };
        let values = {
            let live = self.host.read();
            live.app
                .live_options
                .object_generator_param_values_by_id
                .as_ref()
                .and_then(|by_id| by_id.get(generator))
                .cloned()
        };
        self.plugin_params_form(
            ui,
            ParamTarget::Generator(generator),
            params,
            values.as_ref(),
            |_| None,
        );
    }

    /// The phantom extractor's declared parameters (`buildPhantomParamSliders`).
    /// A parameter only the other method reads (its `requires`) stays
    /// editable — the configuration is kept for when that method is picked —
    /// but is dimmed and says so.
    fn phantom_params(&mut self, ui: &mut Ui, listing: &serde_json::Value, spectral: bool) {
        let Some(params) = listing.get("params").and_then(|p| p.as_array()) else {
            return;
        };
        let values = {
            let live = self.host.read();
            live.app.live_options.phantom_param_values.clone()
        };
        self.plugin_params_form(
            ui,
            ParamTarget::Phantom,
            params,
            values.as_ref(),
            |requires| phantom_gate(requires, spectral),
        );
    }

    /// The web's `confirm('confirm.resetVirtualBed')`, per family: clearing a
    /// family's entries sends every channel back to the generic ones — or, for
    /// the generic family, to the defaults.
    pub(crate) fn placement_reset_modal(&mut self, ctx: &egui::Context) {
        let Some(family) = self.placement_reset_confirm else {
            return;
        };
        let mut run = false;
        let mut cancel = false;
        let family_name = family_label(&self.host.read().app, family);
        let text = t("confirm.resetPlacement").replace("{family}", &family_name);
        let action = if family.is_generic() {
            t("virtualBed.reset")
        } else {
            t("placement.useGeneric")
        };
        let modal = egui::Modal::new(egui::Id::new("placement-reset-confirm"))
            .frame(widgets::modal_frame())
            .show(ctx, |ui| {
                ui.set_max_width(340.0);
                for line in text.split('\n') {
                    if line.is_empty() {
                        ui.add_space(crate::ui::theme::ROW_GAP);
                    } else {
                        ui.label(line);
                    }
                }
                ui.add_space(crate::ui::theme::PANEL_GAP);
                ui.horizontal(|ui| {
                    cancel = ui.button(t("common.cancel")).clicked();
                    run = ui
                        .button(egui::RichText::new(action).color(crate::ui::theme::WARN))
                        .clicked();
                });
            });
        if run {
            // For the profile the question was asked about, and not behind
            // a reconnection.
            self.commit_draft(|host| engine::clear_placement_layout(host, family));
        }
        if run || cancel || modal.should_close() {
            self.placement_reset_confirm = None;
        }
    }
}

/// "Off" plus one entry per declared generator.
fn generator_options(schema: Option<&serde_json::Value>) -> Vec<(String, String)> {
    let mut options = vec![("none".to_owned(), t("twoDSources.objectGenNone").to_owned())];
    let declared = schema
        .and_then(|s| s.as_array())
        .filter(|list| !list.is_empty());
    let Some(list) = declared else {
        // The select's built-in options, kept by the web "as a fallback
        // until the schema arrives / for older renderers" — and for a
        // renderer that publishes an empty list, which left "Off" the only
        // choice here.
        for (id, key) in [
            ("copy_up", "twoDSources.objectGenCopyUp"),
            ("pad", "twoDSources.objectGenPad"),
            ("dirac", "twoDSources.objectGenDirac"),
        ] {
            options.push((id.to_owned(), t(key).to_owned()));
        }
        return options;
    };
    {
        for generator in list {
            let Some(id) = generator.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let label = generator
                .get("i18nKey")
                .and_then(|v| v.as_str())
                .map(|key| t(key))
                .filter(|label| !label.contains('.'))
                .map(|l| l.to_owned())
                .or_else(|| {
                    generator
                        .get("label")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned())
                })
                .unwrap_or_else(|| id.to_owned());
            options.push((id.to_owned(), label));
        }
    }
    options
}

/// `applyPhantomParamGate`: the method a parameter `requires`, when it is
/// not the one running — the i18n key of the note saying so.
fn phantom_gate(requires: &str, spectral: bool) -> Option<&'static str> {
    match requires {
        "broadband" if spectral => Some("twoDSources.phantomBroadbandOnly"),
        "spectral" if !spectral => Some("twoDSources.phantomSpectralOnly"),
        _ => None,
    }
}

/// `effectiveHeightReason` / `effectivePhantomReason`: the stage's own state
/// first, then the master switch, then what the renderer reports.
fn effective_reason(
    configured: bool,
    master: bool,
    processing: Option<&serde_json::Value>,
    key: &str,
) -> String {
    if !configured {
        return "off".to_owned();
    }
    if !master {
        return "master_off".to_owned();
    }
    processing
        .and_then(|p| p.get(key))
        .and_then(|v| v.as_str())
        .unwrap_or("no_stream")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{generator_options, phantom_gate};

    #[test]
    fn an_empty_generator_schema_falls_back_to_the_built_in_generators() {
        let ids = |schema: Option<&serde_json::Value>| {
            generator_options(schema)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        let built_in = ["none", "copy_up", "pad", "dirac"];
        assert_eq!(ids(None), built_in);
        assert_eq!(ids(Some(&serde_json::json!([]))), built_in);
        // A declared list replaces them.
        assert_eq!(
            ids(Some(
                &serde_json::json!([{ "id": "custom", "label": "Custom" }])
            )),
            ["none", "custom"]
        );
    }

    #[test]
    fn a_parameter_is_gated_by_the_method_it_requires() {
        assert_eq!(
            phantom_gate("broadband", true),
            Some("twoDSources.phantomBroadbandOnly")
        );
        assert_eq!(phantom_gate("broadband", false), None);
        assert_eq!(
            phantom_gate("spectral", false),
            Some("twoDSources.phantomSpectralOnly")
        );
        assert_eq!(phantom_gate("spectral", true), None);
        assert_eq!(phantom_gate("anything_else", true), None);
    }
}
