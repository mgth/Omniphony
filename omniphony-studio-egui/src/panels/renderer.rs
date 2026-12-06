//! The renderer panel (`#rendererSection`, `ui/renderer-panel.js`): the
//! output mode, then the groups of the stages that mode renders through —
//! backend, evaluation, distance model, distance diffuse, ramp and crossover
//! for the speaker stage, the four binaural groups for the headphones. A
//! virtual or measured room runs both stages and gets them as the
//! Renderer/Binaural tab pair; the speakers and the direct headphone path run
//! one, and show it without tabs (`RendererTab::on_path`). Laid out as
//! `PANELS.md` says: one group per concern, its key control in the bar, its
//! rows in the inset.

use egui::{RichText, Ui};

use crate::app::StudioSpike;
use crate::host::commands::SharedState;
use crate::host::commands::{binaural, engine, render};
use crate::i18n::{t, tf};
use crate::model::binaural::{OutputMode, RenderPath};
use crate::ui::group::Group;
use crate::ui::help::{self, Help};
use crate::ui::section::Section;
use crate::ui::{icons, theme, widgets};

use super::renderer_perf;

/// Drafts for the few file/path parameters in a generated backend form. Keys
/// include backend identity; storage is bounded to fields visible this frame
/// or the preceding frame, and a new renderer session drops every old draft.
/// The context they are typed in is the application's draft scope, like
/// every other text field: it ends them ([`discard_context`]
/// (Self::discard_context)) and validates their commit.
#[derive(Default)]
pub struct BackendPathDrafts {
    entries: Vec<PathDraft>,
    frame: Option<u64>,
    epoch: Option<u64>,
    /// Advanced when the context is left: part of each field's identity, so
    /// the focus, the selection, the undo history and an input-method
    /// composition of the fields of before reach none of the new ones.
    generation: u64,
    /// The widgets of the fields dropped, by the identity egui knew them
    /// under: their state there is removed at the next draw.
    retired: Vec<egui::Id>,
}
struct PathDraft {
    id: egui::Id,
    seen: u64,
    draft: crate::ui::text_draft::TextDraft,
}
impl BackendPathDrafts {
    /// The context the fields were typed in is over: none of them is shown
    /// again, and those shown next are other widgets.
    pub(crate) fn discard_context(&mut self) {
        self.drop_entries(|_| true);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Drop the entries `gone` names, keeping the identities of their
    /// widgets for [`forget_retired`](Self::forget_retired).
    fn drop_entries(&mut self, gone: impl Fn(&PathDraft) -> bool) {
        let retired = &mut self.retired;
        self.entries.retain(|entry| {
            let drop = gone(entry);
            if drop {
                retired.extend(entry.draft.widgets());
            }
            !drop
        });
    }

    /// Remove from egui the state of the widgets no longer shown.
    ///
    /// A field shown again after frames without it is the widget it was
    /// (same key, same generation): its state is the one in use, and stays.
    fn forget_retired(&mut self, ctx: &egui::Context) {
        let entries = &self.entries;
        for id in self.retired.drain(..) {
            if entries
                .iter()
                .any(|entry| entry.draft.widgets().any(|shown| shown == id))
            {
                continue;
            }
            ctx.data_mut(|data| data.remove::<egui::text_edit::TextEditState>(id));
        }
    }

    fn field(
        &mut self,
        id: egui::Id,
        epoch: u64,
        frame: u64,
    ) -> &mut crate::ui::text_draft::TextDraft {
        if self.epoch != Some(epoch) {
            self.drop_entries(|_| true);
            self.epoch = Some(epoch);
        }
        if self.frame != Some(frame) {
            self.drop_entries(|entry| entry.seen < frame.saturating_sub(1));
            self.frame = Some(frame);
        }
        let index = self
            .entries
            .iter()
            .position(|entry| entry.id == id)
            .unwrap_or_else(|| {
                self.entries.push(PathDraft {
                    id,
                    seen: frame,
                    draft: Default::default(),
                });
                self.entries.len() - 1
            });
        self.entries[index].seen = frame;
        &mut self.entries[index].draft
    }
}

/// Which half of the panel is showing (`body.studio-tab-binaural`). View
/// state, kept in the preferences; Renderer first. A choice only where the
/// render path runs both stages (`RendererTab::on_path`).
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RendererTab {
    #[default]
    Renderer,
    Binaural,
}

impl RendererTab {
    /// The tab drawn on `path` when `self` is the one chosen, and whether
    /// there is a choice to offer. A tab holds the settings of one stage:
    /// the speaker stage (backend, evaluation, distance, ramp), which the
    /// direct headphone path bypasses, and the headphone stage, which the
    /// speakers never reach. Only a room rendered into the ears runs both;
    /// elsewhere the one stage in use is shown and the tab bar is left out.
    /// The chosen tab is not rewritten, so it comes back with the room.
    pub(crate) fn on_path(self, path: RenderPath) -> (RendererTab, bool) {
        match (path.speakers_render(), path.is_binaural()) {
            (true, true) => (self, true),
            (false, _) => (RendererTab::Binaural, false),
            (true, false) => (RendererTab::Renderer, false),
        }
    }
}

/// Evaluation modes, in the select's order.
const EVALUATION_MODES: &[&str] = &[
    "auto",
    "realtime",
    "precomputed_polar",
    "precomputed_cartesian",
];

/// `formatEvaluationModeLabel`.
fn evaluation_label(mode: &str) -> &'static str {
    match mode {
        "auto" => t("common.auto"),
        "realtime" => t("eval.mode.realtime"),
        "precomputed_polar" => t("common.polarShort"),
        "precomputed_cartesian" => t("common.cartesianShort"),
        _ => t("vbap.status.idle"),
    }
}

/// Ramp modes the host accepts. `interp` is deliberately absent: the web
/// select offers it but both the frontend and `control_ramp_mode` drop it.
const RAMP_MODES: &[(&str, &str)] = &[
    ("off", "audio.rampModeOff"),
    ("frame", "audio.rampModeFrame"),
    ("sample", "audio.rampModeSample"),
];

const DISTANCE_MODELS: &[(&str, &str)] = &[
    ("none", "distance.model.none"),
    ("linear", "distance.model.linear"),
    ("quadratic", "distance.model.quadratic"),
    ("inverse-square", "distance.model.inverseSquare"),
];

const METRICS: &[(&str, &str)] = &[
    ("spherical", "distance.metric.spherical"),
    ("chebyshev", "distance.metric.chebyshev"),
];

impl StudioSpike {
    pub(crate) fn renderer_section(&mut self, ui: &mut Ui) {
        let (summary, embedded, decode_thread, path) = {
            let live = self.host.read();
            let path = live.app.render_path();
            let mode = live
                .app
                .render_evaluation_mode_state
                .effective
                .clone()
                .or_else(|| live.app.render_evaluation_mode_state.selection.clone())
                .unwrap_or_else(|| "auto".to_owned());
            // `renderEvaluationMode`: the backend the engine runs, then the
            // mode it evaluates it in.
            let b = &live.app.render_backend_state;
            let backend_id = b
                .effective
                .clone()
                .or_else(|| b.selection.clone())
                .unwrap_or_else(|| "vbap".to_owned());
            let backend = b
                .effective_label
                .clone()
                .filter(|_| b.effective.as_deref() == Some(backend_id.as_str()))
                .unwrap_or_else(|| backend_label(&backend_id));
            let embedded = live
                .app
                .producer_capabilities
                .as_ref()
                .and_then(|c| c.get("variant"))
                .and_then(|v| v.as_str())
                == Some("embedded");
            // No backend evaluates anything on the direct path, and the
            // cards under the header already name it: no summary there.
            let summary = path.speakers_render().then(|| {
                format!(
                    "{backend} / {}",
                    tf("renderer.summary", &[("mode", evaluation_label(&mode))])
                )
            });
            (
                summary,
                embedded,
                // A standalone renderer older than the shared option does
                // not declare it and refuses the write: no switch then.
                (embedded || live.declares_option("decode_thread"))
                    .then(|| live.option_bool("decode_thread").unwrap_or(false)),
                path,
            )
        };
        // The gauge's bar sits in the header, as `#rendererPerfWrap` does, so
        // it stays in view with the section folded; its numbers open the body.
        let perf = self.perf_snapshot();
        // What it sets commits through the drafts' guard: greyed out while
        // the renderer is busy, rather than refused once moved.
        let settled = self.commits_settled();
        let mut section = Section::new("rendererSection", "section.renderer")
            .icon(&crate::ui::icons::SECTION_RENDERER)
            .enabled(settled);
        if let Some(summary) = summary {
            section = section.summary(summary);
        }
        if let Some(perf) = perf {
            section = section.header_widget(move |ui| renderer_perf::perf_bar(ui, &perf));
        }
        section.show_keeping(
            ui,
            self,
            // The output mode stays under the header of the folded section:
            // it is chosen more often than the renderer is tuned.
            |app, ui| app.output_mode_rows(ui, embedded),
            |app, ui| {
                if let Some(perf) = &perf {
                    renderer_perf::perf_readouts(ui, perf);
                }
                // Where decoding runs: a choice that takes effect in a
                // player's embedded engine only. It is offered on the
                // standalone renderer too, which shares the player's config
                // and always decodes on a thread of its own: the note says
                // the switch changes nothing there.
                if let Some(mut on) = decode_thread {
                    if widgets::switch_row_help(
                        ui,
                        t("renderer.decodeThreadLabel"),
                        "help.decodeThread",
                        &mut on,
                    ) {
                        app.set_option("decode_thread", serde_json::json!(on));
                    }
                }
                if !embedded {
                    widgets::note(ui, t("renderer.decodeThreadStandaloneNote"));
                }
                ui.add_space(2.0);
                // The tab bar only where both stages render.
                let (tab, choice) = app.renderer_tab.on_path(path);
                if choice
                    && let Some(tab) = widgets::tab_bar(
                        ui,
                        &app.renderer_tab,
                        &[
                            (RendererTab::Renderer, t("rendererTabs.renderer")),
                            (RendererTab::Binaural, t("rendererTabs.binaural")),
                        ],
                    )
                {
                    app.renderer_tab = tab;
                }
                // Groups in the order their choices constrain one another:
                // the backend first, since it says which evaluation modes
                // exist; the two distance treatments it applies; how gains
                // move between frames; and last the crossover, which belongs
                // to the speaker stage and so follows both tabs of a room.
                match tab {
                    RendererTab::Renderer => {
                        app.backend_group(ui);
                        app.evaluation_group(ui);
                        app.distance_model_group(ui);
                        app.distance_diffuse_group(ui);
                        app.ramp_group(ui);
                    }
                    RendererTab::Binaural => app.binaural_tab(ui),
                }
                if path.speakers_render() {
                    app.crossover_group(ui);
                }
            },
        );
    }

    /// The output mode and, on the player's embedded engine, the note that
    /// it applies at player start: the rows the Renderer and Listening
    /// sections keep in view while folded.
    pub(crate) fn output_mode_rows(&mut self, ui: &mut Ui, embedded: bool) {
        self.output_mode_row(ui);
        if embedded {
            widgets::note(ui, t("outputMode.mpvNote"));
        }
    }

    fn output_mode_row(&mut self, ui: &mut Ui) {
        let current = {
            let live = self.host.read();
            OutputMode::from_state(live.app.binaural.as_ref())
        };
        // Cards rather than a select: the mode decides which stages render
        // and so which groups the section shows, and the three are few
        // enough to stay in view. The title opens the help, under the cards.
        help::label(ui, t("outputMode.selectTitle"), "help.outputMode");
        // Short labels, for a card is a third of a side panel: the two
        // headphone modes are told apart by "virtual room" and by the
        // icons, and the card says the mode's full name on hover.
        let name = |mode: OutputMode| t(mode.i18n_key());
        let chosen = widgets::choice_cards(
            ui,
            &current,
            &[
                widgets::Choice {
                    value: OutputMode::Speaker,
                    icons: &[&icons::SECTION_SPEAKERS],
                    label: name(OutputMode::Speaker),
                    name: name(OutputMode::Speaker),
                },
                widgets::Choice {
                    value: OutputMode::BinauralDirect,
                    icons: &[&icons::HEADPHONES],
                    label: name(OutputMode::BinauralDirect),
                    name: name(OutputMode::BinauralDirect),
                },
                // The virtual room is both: loudspeakers, heard through
                // the headphones.
                widgets::Choice {
                    value: OutputMode::BinauralCascaded,
                    icons: &[&icons::HEADPHONES, &icons::SECTION_SPEAKERS],
                    label: t("outputMode.virtualRoom"),
                    name: name(OutputMode::BinauralCascaded),
                },
            ],
        );
        help::card(ui, "help.outputMode");
        if let Some(chosen) = chosen {
            // The mode drives the source (a measured room is left for KEMAR
            // on the direct path), in one command. Not optimistic: the
            // renderer's echo is what moves the cards, so a rejected change
            // does not leave the UI lying.
            binaural::select_output_mode(&self.host, chosen);
        }
    }

    // ── backend and its schema-generated parameters ──────────────────────

    /// Bar: the title (its help names the chosen backend), the recompute
    /// status, the backend select and — when it differs — what the engine
    /// actually runs. Inset: the backend's own parameters.
    fn backend_group(&mut self, ui: &mut Ui) {
        let (selection, effective, effective_label, available, values, frozen, status) = {
            let live = self.host.read();
            let b = &live.app.render_backend_state;
            (
                b.selection.clone().unwrap_or_else(|| "vbap".to_owned()),
                b.effective.clone(),
                b.effective_label.clone(),
                b.available_backends.clone(),
                b.backend_param_values_by_id.clone(),
                b.frozen_speakers,
                vbap_status(
                    &live.app.recompute_error,
                    live.app.vbap_recomputing,
                    live.recompute_timed_out,
                ),
            )
        };
        let backends = backend_list(&available);
        let selected_label = backends
            .iter()
            .find(|(id, _)| *id == selection)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| selection.clone());
        // What the engine runs, when that is not what was asked for: a build
        // that failed, or a backend the engine substituted.
        let running = effective
            .as_ref()
            .filter(|id| **id != selection)
            .map(|id| effective_label.clone().unwrap_or_else(|| backend_label(id)));
        // The script backend follows the selection so its file field stays
        // reachable while its build fails; everything else follows what the
        // engine actually runs.
        let visible = if selection == "script" {
            selection.clone()
        } else {
            effective.clone().unwrap_or_else(|| selection.clone())
        };
        let mut chosen = selection.clone();
        let mut group =
            Group::new(t("backend.title")).overlay(|| backend_overlay(&selection, &backends));
        // Only while there is something to say: at rest the web shows an em
        // dash, which next to a title reads as punctuation.
        if let Some((text, colour)) = status {
            group = group.status(text, colour);
        }
        group
            .actions(|ui| {
                if let Some(running) = &running {
                    ui.add(
                        egui::Label::new(
                            RichText::new(running)
                                .size(theme::FONT_SIZE_SMALL)
                                .color(theme::TEXT_MUTED),
                        )
                        .truncate(),
                    );
                }
                ui.add_enabled_ui(!frozen, |ui| {
                    widgets::bounded_combo(ui, 150.0, |ui, w| {
                        egui::ComboBox::from_id_salt("render-backend")
                            .selected_text(&selected_label)
                            .width(w)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for (id, label) in &backends {
                                    widgets::option_value(ui, &mut chosen, id, label);
                                }
                            })
                    });
                });
            })
            .show(ui, |ui| {
                // `hybrid` has a bespoke panel of its own, not a generated one.
                if visible == "hybrid" {
                    self.hybrid_block(ui, &available, &values);
                } else {
                    self.backend_params_for(ui, &visible, &available, &values);
                }
            });
        if chosen != selection && !chosen.is_empty() {
            // The choice of the renderer and profile shown, not of one a
            // reconnection is replacing.
            self.commit_draft(|host| render::control_render_backend(host, chosen));
        }
    }

    /// One control per declared parameter of the visible backend
    /// (`renderGenericBackendParams`). The schema is the renderer's; nothing
    /// here is hard-coded per backend.
    pub(crate) fn backend_params_for(
        &mut self,
        ui: &mut Ui,
        backend: &str,
        available: &serde_json::Value,
        values: &serde_json::Value,
    ) {
        let Some(params) = available
            .as_array()
            .and_then(|list| {
                list.iter()
                    .find(|b| b.get("id").and_then(|v| v.as_str()) == Some(backend))
            })
            .and_then(|b| b.get("params"))
            .and_then(|p| p.as_array())
        else {
            return;
        };
        self.plugin_params_form(
            ui,
            ParamTarget::Backend(backend),
            params,
            values.get(backend),
            |_| None,
        );
    }

    /// One control per declared parameter of a plugin — a backend, an object
    /// generator or the phantom stage, which all publish the same
    /// `ParamSpec` schema — seeded from `values` (the plugin's stored
    /// `{ key: value }`) or the declared default. `gate` reads a parameter's
    /// `requires` and returns the i18n key of the note shown, dimmed, while
    /// that requirement is not met; the control stays editable, the
    /// configuration being kept for when it is.
    pub(crate) fn plugin_params_form(
        &mut self,
        ui: &mut Ui,
        target: ParamTarget<'_>,
        params: &[serde_json::Value],
        values: Option<&serde_json::Value>,
        gate: impl Fn(&str) -> Option<&'static str>,
    ) {
        self.backend_path_edits.forget_retired(ui.ctx());
        // A path is typed only over the value of the profile shown, where
        // it could be committed: not while a connection is being made or
        // the renderer's values are awaited.
        let context_current =
            crate::host::commands::layout_io::DraftContext::fields_settled(&self.host);
        let salt = target.salt();
        for spec in params {
            let Some(key) = spec.get("key").and_then(|v| v.as_str()) else {
                continue;
            };
            let value = values
                .and_then(|v| v.get(key))
                .cloned()
                .or_else(|| spec.get("default").cloned())
                .unwrap_or(serde_json::Value::Null);
            let gated = spec
                .get("requires")
                .and_then(|v| v.as_str())
                .and_then(&gate);
            // Of this plugin's parameter: a press or a drag begun on a row
            // that another plugin's or another parameter's row replaced
            // (the form follows the renderer's schema) is not one on that.
            let row = ui.push_id(("plugin-param-row", salt, key), |ui| {
                if gated.is_some() {
                    ui.multiply_opacity(0.7);
                }
                self.param_control(ui, &target, salt, key, spec, &value, context_current)
            });
            if let Some(note) = gated {
                row.response.on_hover_text(t(note));
            }
            if let Some(sent) = row.inner {
                self.send_plugin_param(&target, key, spec, sent);
            }
        }
    }

    /// The control of one declared parameter; `Some(value)` when it was
    /// edited this frame.
    #[allow(clippy::too_many_arguments)]
    fn param_control(
        &mut self,
        ui: &mut Ui,
        target: &ParamTarget<'_>,
        salt: (&'static str, &str),
        key: &str,
        spec: &serde_json::Value,
        value: &serde_json::Value,
        context_current: bool,
    ) -> Option<serde_json::Value> {
        let label = param_label(key, spec);
        // The plugin's own description, or the Studio's translation of it;
        // opened from the parameter's name, not always on show.
        let help_text = param_help(key, spec);
        let help = Help::text(
            ("plugin-param", salt, key),
            help_text.as_deref().unwrap_or(""),
        );
        let kind = spec.get("kind");
        let kind_type = kind
            .and_then(|k| k.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("float");
        match kind_type {
            "bool" => {
                let mut on = value.as_bool().unwrap_or(false);
                widgets::switch_row_help(ui, &label, help, &mut on).then(|| serde_json::json!(on))
            }
            "enum" => {
                let current = value.as_str().unwrap_or("").to_owned();
                let options: Vec<(String, String)> = kind
                    .and_then(|k| k.get("options"))
                    .and_then(|o| o.as_array())
                    .map(|list| {
                        list.iter()
                            .map(|o| {
                                let v = o
                                    .get("value")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let l = option_label(key, &v, o);
                                (v, l)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut chosen = current.clone();
                widgets::label_row_help(ui, &label, help, |ui| {
                    widgets::bounded_combo(ui, 150.0, |ui, w| {
                        egui::ComboBox::from_id_salt(("plugin-param", salt, key))
                            .selected_text(
                                options
                                    .iter()
                                    .find(|(v, _)| *v == current)
                                    .map(|(_, l)| l.clone())
                                    .unwrap_or_else(|| current.clone()),
                            )
                            .width(w)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for (v, l) in &options {
                                    widgets::option_value(ui, &mut chosen, v, l);
                                }
                            })
                    });
                });
                (chosen != current).then(|| serde_json::json!(chosen))
            }
            // A file lives on the renderer and moves over the backend file
            // controls, so only a backend can declare one.
            "path" | "file" => {
                let ParamTarget::Backend(backend) = *target else {
                    return None;
                };
                let source = value.as_str().unwrap_or("");
                let mut committed = None;
                let extensions: Vec<String> = kind
                    .and_then(|k| k.get("extensions"))
                    .and_then(|v| v.as_array())
                    .map(|list| {
                        list.iter()
                            .filter_map(|e| e.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let editable = kind
                    .and_then(|k| k.get("editable"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let language = kind
                    .and_then(|k| k.get("language"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                // A path only means something to the renderer when it is
                // the renderer's own filesystem, so Browse is offered only
                // then; the editor works either way, because it moves the
                // bytes rather than the path.
                let local = crate::host::commands::app::renderer_is_local(&self.host);
                let can_pick = self.frame_picker_opens(true);
                let mut browse = false;
                let mut edit = false;
                let epoch = self
                    .osc_stats
                    .connection_epoch
                    .load(std::sync::atomic::Ordering::Relaxed);
                ui.add_enabled_ui(context_current, |ui| {
                    widgets::label_row_help(ui, &label, help, |ui| {
                        // Of this backend's file: a press released after
                        // another key took the row opens nothing.
                        ui.push_id(("backend-file-actions", backend, key), |ui| {
                            if editable {
                                edit = ui.button(t("backend.file.edit")).clicked();
                            }
                            if local {
                                browse = ui
                                    .add_enabled(
                                        can_pick,
                                        egui::Button::new(t("backend.file.browse")),
                                    )
                                    .clicked();
                            }
                        });
                        let generation = self.backend_path_edits.generation;
                        let field = ("backend-file", backend, key, epoch, generation);
                        let draft = self.backend_path_edits.field(
                            ui.make_persistent_id(field),
                            epoch,
                            ui.ctx().cumulative_frame_nr(),
                        );
                        if edit || browse {
                            draft.discard();
                        }
                        let hint = match extensions.first() {
                            Some(ext) => format!("name.{ext}"),
                            None if kind_type == "path" => "/path/to/backend.lua".to_owned(),
                            None => "name.ext".to_owned(),
                        };
                        committed = draft.show(ui, field, source, &hint, 120.0, true);
                    });
                });
                if edit {
                    self.open_script_editor(backend, key, language, extensions.clone());
                }
                if browse {
                    self.pick_files(
                        ui.ctx(),
                        crate::ui::file_dialogs::Purpose::Backend {
                            backend: backend.to_owned(),
                            key: key.to_owned(),
                        },
                        &extensions,
                    );
                }
                committed.map(serde_json::Value::String)
            }
            _ => {
                let is_int = kind_type == "int";
                let min = kind
                    .and_then(|k| k.get("min"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0) as f32;
                let max = kind
                    .and_then(|k| k.get("max"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1.0) as f32;
                let step = if is_int {
                    1.0
                } else {
                    kind.and_then(|k| k.get("step"))
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.01)
                };
                let unit = spec
                    .get("unit")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let mut number = value.as_f64().unwrap_or(min as f64) as f32;
                widgets::value_slider_help(
                    ui,
                    &label,
                    help,
                    &mut number,
                    min..=max,
                    step,
                    move |v| format_param_value(v, step, &unit),
                )
                .then(|| {
                    if is_int {
                        serde_json::json!(number.round() as i64)
                    } else {
                        serde_json::json!(number as f64)
                    }
                })
            }
        }
    }

    /// Send an edited value to its plugin: a backend's through
    /// `/backend/param` (the renderer echoes it), a generator's or the
    /// phantom stage's kept at once as well, so the slider does not snap
    /// back until the echo arrives.
    fn send_plugin_param(
        &self,
        target: &ParamTarget<'_>,
        key: &str,
        spec: &serde_json::Value,
        value: serde_json::Value,
    ) {
        match *target {
            ParamTarget::Backend(backend) => {
                let kind_type = spec
                    .get("kind")
                    .and_then(|k| k.get("type"))
                    .and_then(|v| v.as_str());
                if matches!(kind_type, Some("path" | "file")) {
                    // Typed text, committed like every other draft: only to
                    // the session and profile, and over the values, it was
                    // typed under.
                    self.commit_draft(|host| {
                        render::control_backend_param(
                            host,
                            key.to_owned(),
                            value,
                            Some(backend.to_owned()),
                        )
                    });
                } else {
                    self.send_backend_param(backend, key, value);
                }
            }
            ParamTarget::Generator(generator) => {
                self.commit_draft(|host| {
                    engine::set_object_generator_param(host, generator, key, value)
                });
            }
            ParamTarget::Phantom => {
                self.commit_draft(|host| engine::set_phantom_extract_param(host, key, value));
            }
        }
    }

    /// `sendBackendParam`: no optimistic write, the renderer echoes the value.
    fn send_backend_param(&self, backend: &str, key: &str, value: serde_json::Value) {
        self.commit_draft(|host| {
            render::control_backend_param(host, key.to_owned(), value, Some(backend.to_owned()))
        });
    }

    // ── evaluation ───────────────────────────────────────────────────────

    /// Bar: the mode select and, while the choice is `auto`, the mode it
    /// resolved to (while the grid follows the bridge, the bridge it comes
    /// from). Inset: the "Follow the bridge" switch, the grid of the
    /// precomputed mode in force — the bridge's, read-only, while it follows
    /// it —, rendering below the floor, then the interpolation switch and the
    /// size intervals — nothing at all in realtime with a backend that cannot
    /// size events.
    fn evaluation_group(&mut self, ui: &mut Ui) {
        let (
            selection,
            effective,
            allowed,
            caps,
            cartesian,
            polar,
            allow_neg_z,
            interpolation,
            intervals,
            meters_per_unit,
            grid_source,
            bridge_grid,
            bridge_name,
        ) = {
            let live = self.host.read();
            let s = &live.app.render_evaluation_mode_state;
            (
                s.selection.clone().unwrap_or_else(|| "auto".to_owned()),
                s.effective.clone(),
                if live
                    .app
                    .render_backend_state
                    .allowed_evaluation_modes
                    .is_empty()
                {
                    EVALUATION_MODES.iter().map(|m| (*m).to_owned()).collect()
                } else {
                    live.app
                        .render_backend_state
                        .allowed_evaluation_modes
                        .clone()
                },
                live.app.render_backend_state.capabilities.clone(),
                live.app.vbap_cartesian.clone(),
                live.app.vbap_polar.clone(),
                live.app.vbap_allow_negative_z,
                live.app.vbap_polar.position_interpolation.unwrap_or(true),
                live.app.object_size_intervals,
                // Room scale: metres per scene unit, from the renderer's room domain.
                live.app.room_ratio.scale_m.max(0.001),
                live.app.evaluation_grid.clone(),
                live.app.evaluation_grid_bridge.clone(),
                // The file the hinting bridge was loaded from.
                live.app
                    .evaluation_grid_bridge
                    .as_ref()
                    .and_then(|grid| grid.bridge_index)
                    .and_then(|index| live.app.render_bridges.as_ref()?.bridges.get(index))
                    .map(|bridge| {
                        std::path::Path::new(&bridge.path).file_name().map_or_else(
                            || bridge.path.clone(),
                            |name| name.to_string_lossy().into_owned(),
                        )
                    }),
            )
        };
        // `None` from a renderer before the setting: no switch, as before.
        let follows = grid_source.as_deref() == Some("bridge");
        let forced = grid_source.as_deref() == Some("custom");
        // While the grid follows the bridge, what is shown is the bridge's.
        let (selection, cartesian, allow_neg_z) = match (&bridge_grid, follows) {
            (Some(grid), true) => (
                grid.mode.clone(),
                crate::model::app_state::VbapCartesian {
                    x_size: Some(grid.x_size),
                    y_size: Some(grid.y_size),
                    z_size: Some(grid.z_size),
                    z_neg_size: Some(grid.z_neg_size),
                },
                Some(grid.allow_negative_z),
            ),
            _ => (selection, cartesian, allow_neg_z),
        };
        // A forced grid has a concrete mode.
        let allowed: Vec<String> = allowed
            .into_iter()
            .filter(|mode| !(forced && mode == "auto"))
            .collect();
        // What the engine resolved the choice to, when that says more than
        // the choice itself; the bridge the grid comes from while it follows
        // it.
        let resolved = if follows {
            bridge_name.map(|name| tf("evaluation.grid.fromBridge", &[("bridge", &name)]))
        } else {
            effective
                .as_ref()
                .filter(|mode| **mode != selection)
                .map(|mode| evaluation_label(mode).to_owned())
        };
        // Which grid block applies: `auto` follows the effective mode.
        let visible_mode = if selection == "auto" {
            effective.clone().unwrap_or_else(|| "auto".to_owned())
        } else {
            selection.clone()
        };
        let supports_cartesian = caps
            .as_ref()
            .is_none_or(|c| c.supports_precomputed_cartesian);
        let supports_polar = caps.as_ref().is_none_or(|c| c.supports_precomputed_polar);
        let show_cartesian = visible_mode == "precomputed_cartesian" && supports_cartesian;
        let show_polar = visible_mode == "precomputed_polar" && supports_polar;
        // Hidden only when the backend says it cannot size events.
        let supports_size = caps.as_ref().is_none_or(|c| c.supports_spread);

        let mut chosen = selection.clone();
        Group::new(t("evaluation.title"))
            .info("evaluation")
            .actions(|ui| {
                if let Some(resolved) = resolved {
                    ui.label(
                        RichText::new(resolved)
                            .size(theme::FONT_SIZE_SMALL)
                            .color(theme::TEXT_MUTED),
                    );
                }
                // The bridge's mode while the grid follows it: shown, not
                // editable.
                ui.add_enabled_ui(!follows, |ui| {
                    widgets::bounded_combo(ui, 150.0, |ui, w| {
                        egui::ComboBox::from_id_salt("evaluation-mode")
                            .selected_text(evaluation_label(&selection))
                            .width(w)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for mode in &allowed {
                                    widgets::option_value(
                                        ui,
                                        &mut chosen,
                                        mode,
                                        evaluation_label(mode),
                                    );
                                }
                            })
                    })
                });
            })
            .show(ui, |ui| {
                if grid_source.is_some() {
                    let mut follow = follows;
                    if widgets::switch_row_help(
                        ui,
                        t("evaluation.grid.followBridge"),
                        "help.eval.gridSource",
                        &mut follow,
                    ) {
                        render::set_evaluation_grid_follows_bridge(&self.host, follow);
                    }
                }
                if show_cartesian {
                    self.cartesian_grid(ui, &cartesian, allow_neg_z, meters_per_unit, !follows);
                }
                if show_polar {
                    self.polar_grid(ui, &polar, allow_neg_z);
                }
                if grid_source.is_some() {
                    let mut below = allow_neg_z.unwrap_or(false);
                    let toggled = ui
                        .add_enabled_ui(!follows, |ui| {
                            widgets::switch_row_help(
                                ui,
                                t("evaluation.allowNegativeZ"),
                                "help.eval.allowNegativeZ",
                                &mut below,
                            )
                        })
                        .inner;
                    if toggled {
                        render::set_vbap_allow_negative_z(&self.host, below);
                    }
                }
                if show_cartesian || show_polar {
                    let mut on = interpolation;
                    if widgets::switch_row_help(
                        ui,
                        t("vbap.positionInterpolation"),
                        "help.vbap.positionInterpolation",
                        &mut on,
                    ) {
                        render::control_render_evaluation_position_interpolation(
                            &self.host,
                            i32::from(on),
                        );
                    }
                }
                if supports_size {
                    let mut value = intervals;
                    widgets::label_row_help(
                        ui,
                        t("evaluation.objectSizeIntervals"),
                        "help.eval.objectSizeIntervals",
                        |ui| {
                            if ui
                                .add(egui::DragValue::new(&mut value).range(0..=u32::MAX))
                                .changed()
                            {
                                render::control_render_evaluation_object_size_intervals(
                                    &self.host,
                                    value as i32,
                                );
                            }
                        },
                    );
                }
            });
        if chosen != selection && allowed.contains(&chosen) {
            // The choice of the renderer and profile shown, not of one a
            // reconnection is replacing.
            self.commit_draft(|host| render::control_render_evaluation_mode(host, chosen));
        }
    }

    /// The cartesian grid's four counts and the step each makes; read-only
    /// unless `editable` (the grid follows the bridge).
    fn cartesian_grid(
        &mut self,
        ui: &mut Ui,
        cartesian: &crate::model::app_state::VbapCartesian,
        allow_neg_z: Option<bool>,
        meters_per_unit: f64,
        editable: bool,
    ) {
        help::label(
            ui,
            RichText::new(t("eval.cartesianGrid"))
                .size(theme::FONT_SIZE_SMALL)
                .color(theme::TEXT_MUTED),
            "help.eval.cartesianGrid",
        );
        help::card(ui, "help.eval.cartesianGrid");
        ui.horizontal(|ui| {
            // Steps are the room extent over the count: 2 units across X
            // and Y, 1 unit up.
            self.grid_field(
                ui,
                "X",
                cartesian.x_size,
                1,
                editable,
                render::control_render_evaluation_cartesian_x_size,
            );
            self.grid_field(
                ui,
                "Y",
                cartesian.y_size,
                1,
                editable,
                render::control_render_evaluation_cartesian_y_size,
            );
            self.grid_field(
                ui,
                "Z+",
                cartesian.z_size,
                1,
                editable,
                render::control_render_evaluation_cartesian_z_size,
            );
            self.grid_field(
                ui,
                "Z-",
                cartesian.z_neg_size,
                0,
                editable,
                render::control_render_evaluation_cartesian_z_neg_size,
            );
        });
        ui.horizontal(|ui| {
            step_label(
                ui,
                cartesian
                    .x_size
                    .map(|n| 2.0 / n as f64 * meters_per_unit * 1000.0),
                "mm",
            );
            step_label(
                ui,
                cartesian
                    .y_size
                    .map(|n| 2.0 / n as f64 * meters_per_unit * 1000.0),
                "mm",
            );
            step_label(
                ui,
                cartesian
                    .z_size
                    .map(|n| 1.0 / n as f64 * meters_per_unit * 1000.0),
                "mm",
            );
            let z_neg = cartesian
                .z_neg_size
                .filter(|n| *n > 0 && allow_neg_z != Some(false))
                .map(|n| 1.0 / n as f64 * meters_per_unit * 1000.0);
            step_label(ui, z_neg, "mm");
        });
    }

    /// The polar grid's three resolutions, the step each makes, and the
    /// distance the grid reaches.
    fn polar_grid(
        &mut self,
        ui: &mut Ui,
        polar: &crate::model::app_state::VbapPolar,
        allow_neg_z: Option<bool>,
    ) {
        help::label(
            ui,
            RichText::new(t("eval.polarGrid"))
                .size(theme::FONT_SIZE_SMALL)
                .color(theme::TEXT_MUTED),
            "help.eval.polarGrid",
        );
        help::card(ui, "help.eval.polarGrid");
        ui.horizontal(|ui| {
            self.grid_field(
                ui,
                "az",
                polar.azimuth_resolution,
                1,
                true,
                render::control_render_evaluation_polar_azimuth_resolution,
            );
            self.grid_field(
                ui,
                "el",
                polar.elevation_resolution,
                1,
                true,
                render::control_render_evaluation_polar_elevation_resolution,
            );
            self.grid_field(
                ui,
                "d",
                polar.distance_res,
                1,
                true,
                render::control_render_evaluation_polar_distance_res,
            );
        });
        ui.horizontal(|ui| {
            step_label(ui, polar.azimuth_resolution.map(|n| 360.0 / n as f64), "°");
            let elevation_span = if allow_neg_z == Some(false) {
                90.0
            } else {
                180.0
            };
            step_label(
                ui,
                polar
                    .elevation_resolution
                    .map(|n| elevation_span / n as f64),
                "°",
            );
            let distance_step = match (polar.distance_max, polar.distance_res) {
                (Some(max), Some(res)) if res > 0 => Some(max / res as f64),
                _ => None,
            };
            step_label(ui, distance_step, "");
        });
        let mut distance_max = polar.distance_max.unwrap_or(2.0) as f32;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("d max")
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_MUTED),
            );
            if ui
                .add(
                    egui::DragValue::new(&mut distance_max)
                        .speed(0.01)
                        .range(0.01..=f32::MAX),
                )
                .changed()
            {
                render::control_render_evaluation_polar_distance_max(&self.host, distance_max);
            }
        });
    }

    /// One integer field of an evaluation grid. `floor` is the smallest value
    /// the renderer accepts (1 everywhere but the negative-Z count); shown,
    /// not editable, unless `editable`.
    fn grid_field(
        &mut self,
        ui: &mut Ui,
        placeholder: &str,
        current: Option<u32>,
        floor: u32,
        editable: bool,
        send: fn(&SharedState, i32),
    ) {
        let mut value = current.unwrap_or(floor);
        ui.vertical(|ui| {
            ui.label(
                RichText::new(placeholder)
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_MUTED),
            );
            let changed = ui
                .add_enabled_ui(editable, |ui| {
                    ui.add_sized(
                        egui::vec2(48.0, ui.spacing().interact_size.y),
                        egui::DragValue::new(&mut value).range(floor..=u32::MAX),
                    )
                    .changed()
                })
                .inner;
            if changed && editable {
                send(&self.host, value.max(floor) as i32);
            }
        });
    }

    // ── distance, ramp, crossover ────────────────────────────────────────

    /// Bar: the model select. Inset: its metric, once there is a model.
    fn distance_model_group(&mut self, ui: &mut Ui) {
        let (value, metric) = {
            let live = self.host.read();
            (
                live.app
                    .distance_model
                    .value
                    .clone()
                    .unwrap_or_else(|| "none".into()),
                live.app
                    .distance_model
                    .metric
                    .clone()
                    .unwrap_or_else(|| "spherical".into()),
            )
        };
        let value = if DISTANCE_MODELS.iter().any(|(id, _)| *id == value) {
            value
        } else {
            "none".to_owned()
        };
        let mut chosen = value.clone();
        let picked_metric = Group::new(t("distance.model"))
            .overlay(|| help::Overlay::keys("distance.modelInfoTitle", "distance.modelInfoBody"))
            .actions(|ui| {
                widgets::bounded_combo(ui, 150.0, |ui, w| {
                    egui::ComboBox::from_id_salt("distance-model")
                        .selected_text(t(DISTANCE_MODELS
                            .iter()
                            .find(|(id, _)| *id == value)
                            .map(|(_, key)| *key)
                            .unwrap_or("distance.model.none")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, key) in DISTANCE_MODELS {
                                ui.selectable_value(&mut chosen, (*id).to_owned(), t(key));
                            }
                        })
                });
            })
            .show(ui, |ui| {
                // The metric only means something once a model is applied.
                (value != "none")
                    .then(|| {
                        self.metric_row(
                            ui,
                            "distance-model-metric",
                            "help.distanceModel.metric",
                            &metric,
                        )
                    })
                    .flatten()
            });
        if chosen != value {
            self.commit_draft(|host| render::control_distance_model(host, chosen));
        }
        if let Some(metric) = picked_metric {
            self.commit_draft(|host| render::control_distance_model_metric(host, metric));
        }
    }

    /// Bar: the effect's switch. Inset: its parameters, while it is on.
    fn distance_diffuse_group(&mut self, ui: &mut Ui) {
        let state = {
            let live = self.host.read();
            live.app.distance_diffuse.clone()
        };
        let enabled = state.enabled.unwrap_or(false);
        let mut on = enabled;
        Group::new(t("distance.title"))
            .info("distance")
            .actions(|ui| {
                widgets::switch(ui, &mut on, t("distance.title"));
            })
            .show(ui, |ui| {
                // The parameters collapse with the effect, as in the web panel.
                if !enabled {
                    return;
                }
                let metric = state.metric.clone().unwrap_or_else(|| "spherical".into());
                if let Some(chosen) = self.metric_row(
                    ui,
                    "distance-diffuse-metric",
                    "help.distanceDiffuse.metric",
                    &metric,
                ) {
                    self.commit_draft(|host| render::control_distance_diffuse_metric(host, chosen));
                }
                self.mirror_axes_rows(ui, state.mirror_axes.unwrap_or_default());
                let mut threshold = state.threshold.unwrap_or(1.0) as f32;
                if widgets::value_slider_help(
                    ui,
                    t("distance.threshold"),
                    "help.distanceDiffuse.threshold",
                    &mut threshold,
                    0.1..=2.0,
                    0.01,
                    |v| format!("{v:.2}"),
                ) {
                    render::control_distance_diffuse_threshold(&self.host, threshold);
                }
                let mut curve = state.curve.unwrap_or(1.0) as f32;
                if widgets::value_slider_help(
                    ui,
                    t("distance.curve"),
                    "help.distanceDiffuse.curve",
                    &mut curve,
                    0.5..=2.0,
                    0.05,
                    |v| format!("{v:.2}"),
                ) {
                    render::control_distance_diffuse_curve(&self.host, curve);
                }
            });
        if on != enabled {
            render::control_distance_diffuse_enabled(&self.host, i32::from(on));
        }
    }

    /// "Mirror axes": the symmetry the flips make, named, and one switch per
    /// axis under it in the web's quieter sub-row style.
    fn mirror_axes_rows(&mut self, ui: &mut Ui, axes: crate::model::app_state::MirrorAxes) {
        widgets::label_row_help(
            ui,
            t("distance.mirrorAxes"),
            "help.distanceDiffuse.mirrorAxes",
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(t(axes.symmetry_key()))
                            .size(theme::FONT_SIZE_SMALL)
                            .color(theme::TEXT_FAINT),
                    )
                    .truncate(),
                );
            },
        );
        let mut next = axes;
        for (key, on) in [
            ("distance.mirrorAxis.x", &mut next.x),
            ("distance.mirrorAxis.y", &mut next.y),
            ("distance.mirrorAxis.z", &mut next.z),
        ] {
            // `.switch-row` at 0.7rem in `#8fa6bd`.
            widgets::label_row(
                ui,
                RichText::new(t(key))
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_FAINT),
                |ui| widgets::switch(ui, on, t(key)),
            );
        }
        if next != axes {
            render::control_distance_diffuse_mirror_axes(&self.host, next);
        }
    }

    /// Bar: how gains move between frames. Inset, per sample only: how many
    /// samples apart a moving object's gains are looked up.
    fn ramp_group(&mut self, ui: &mut Ui) {
        let (current, stride) = {
            let live = self.host.read();
            (
                live.app
                    .audio
                    .ramp_mode
                    .clone()
                    .unwrap_or_else(|| "sample".into()),
                live.option_f64("sample_ramp_stride").unwrap_or(8.0),
            )
        };
        let current = if RAMP_MODES.iter().any(|(id, _)| *id == current) {
            current
        } else {
            "sample".to_owned()
        };
        let mut chosen = current.clone();
        let mut stride = stride as f32;
        let stride_changed = Group::new(t("renderer.rampTitle"))
            .info("rampMode")
            .actions(|ui| {
                widgets::bounded_combo(ui, 140.0, |ui, w| {
                    egui::ComboBox::from_id_salt("ramp-mode")
                        .selected_text(t(RAMP_MODES
                            .iter()
                            .find(|(id, _)| *id == current)
                            .map(|(_, key)| *key)
                            .unwrap_or("audio.rampModeSample")))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (id, key) in RAMP_MODES {
                                ui.selectable_value(&mut chosen, (*id).to_owned(), t(key));
                            }
                        })
                });
            })
            .show(ui, |ui| {
                current == "sample"
                    && widgets::value_slider_help(
                        ui,
                        t("audio.sampleRampStride"),
                        "help.audio.sampleRampStride",
                        &mut stride,
                        1.0..=32.0,
                        1.0,
                        |v| format!("{v:.0}"),
                    )
            });
        if chosen != current {
            // The choice of the renderer and profile shown, not of one a
            // reconnection is replacing.
            self.commit_draft(|host| engine::control_ramp_mode(host, chosen));
        }
        if stride_changed {
            self.set_option(
                "sample_ramp_stride",
                serde_json::json!(stride.round() as i64),
            );
        }
    }

    /// Shown wherever the speaker stage renders, on both tabs of a room.
    /// Bar: the filter. Inset: the FIR's transition
    /// width while that is the filter, and what the renderer actually built.
    fn crossover_group(&mut self, ui: &mut Ui) {
        let (crossover, kind, transition) = {
            let live = self.host.read();
            (
                live.app.live_options.crossover.clone(),
                live.option_str("crossover_type")
                    .unwrap_or_else(|| "lr4".into()),
                live.option_f64("crossover_fir_transition_ratio")
                    .unwrap_or(0.5),
            )
        };
        let mut chosen = kind.clone();
        let mut ratio = transition as f32;
        let ratio_changed = Group::new(t("renderer.crossoverTitle"))
            .help("help.renderer.crossoverType")
            .actions(|ui| {
                widgets::bounded_combo(ui, 160.0, |ui, w| {
                    egui::ComboBox::from_id_salt("crossover-type")
                        .selected_text(t(if kind == "fir" {
                            "renderer.crossoverType.fir"
                        } else {
                            "renderer.crossoverType.lr4"
                        }))
                        .width(w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut chosen,
                                "lr4".to_owned(),
                                t("renderer.crossoverType.lr4"),
                            );
                            ui.selectable_value(
                                &mut chosen,
                                "fir".to_owned(),
                                t("renderer.crossoverType.fir"),
                            );
                        })
                });
            })
            .show(ui, |ui| {
                let changed = kind == "fir"
                    && widgets::value_slider_help(
                        ui,
                        t("renderer.crossoverTransitionLabel"),
                        "help.renderer.crossoverTransition",
                        &mut ratio,
                        0.05..=2.0,
                        0.05,
                        |v| format!("{v:.2}"),
                    );
                widgets::note(ui, &crossover_info(crossover.as_ref()));
                changed
            });
        if chosen != kind {
            self.set_option("crossover_type", serde_json::json!(chosen));
        }
        if ratio_changed {
            self.set_option(
                "crossover_fir_transition_ratio",
                serde_json::json!(ratio as f64),
            );
        }
    }

    /// The spherical/Chebyshev select shared by both distance groups.
    fn metric_row(&mut self, ui: &mut Ui, id: &str, help: &str, current: &str) -> Option<String> {
        let mut chosen = current.to_owned();
        widgets::label_row_help(ui, t("distance.metric"), help, |ui| {
            widgets::bounded_combo(ui, 130.0, |ui, w| {
                egui::ComboBox::from_id_salt(id)
                    .selected_text(t(METRICS
                        .iter()
                        .find(|(v, _)| *v == current)
                        .map(|(_, key)| *key)
                        .unwrap_or("distance.metric.spherical")))
                    .width(w)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for (v, key) in METRICS {
                            ui.selectable_value(&mut chosen, (*v).to_owned(), t(key));
                        }
                    })
            });
        });
        (chosen != current).then_some(chosen)
    }

    /// Ask the core whether an unanswered recompute has run out of time, and
    /// come back when it would: the deadline must not wait for a frame that
    /// something else happens to draw.
    pub(crate) fn check_recompute_ack(&mut self, ctx: &egui::Context) {
        let now = std::time::Instant::now();
        if let Some(deadline) = crate::host::commands::render::tick_recompute(&self.host, now) {
            ctx.request_repaint_after(deadline.saturating_duration_since(now));
        }
    }

    /// `control_option`: the registry message, which applies the value too.
    pub(crate) fn set_option(&mut self, key: &str, value: serde_json::Value) {
        // The option of the renderer and profile shown, not of one a
        // reconnection is replacing.
        self.commit_draft(|host| engine::control_option(host, key.to_owned(), value));
    }
}

/// `.vbap-step`: the grid's step, or an em dash when it is unknown.
fn step_label(ui: &mut Ui, value: Option<f64>, unit: &str) {
    let text = match value {
        Some(v) if unit == "mm" => format!("{v:.1}mm"),
        Some(v) if unit == "°" => format!("{v:.2}°"),
        Some(v) => format!("{v:.3}"),
        None => "—".to_owned(),
    };
    ui.add_sized(
        egui::vec2(48.0, ui.spacing().interact_size.y),
        egui::Label::new(
            RichText::new(text)
                .size(theme::FONT_SIZE_SMALL)
                .color(theme::TEXT_DIM),
        ),
    );
}

/// `#crossoverInfo`: what the renderer actually built.
fn crossover_info(crossover: Option<&serde_json::Value>) -> String {
    let Some(c) = crossover else {
        return t("renderer.crossoverInfoNone").to_owned();
    };
    let bands = c.get("bands").and_then(|v| v.as_u64()).unwrap_or(0);
    if bands <= 1 {
        return t("renderer.crossoverInfoNone").to_owned();
    }
    let low = c
        .get("cutoffsHz")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_f64())
        .map(|v| format!("{}", v.round()))
        .unwrap_or_else(|| "—".to_owned());
    let bands = bands.to_string();
    if c.get("engine").and_then(|v| v.as_str()) == Some("fir") {
        let taps = c
            .get("taps")
            .and_then(|v| v.as_u64())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "—".to_owned());
        let latency = c.get("latencyMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
        tf(
            "renderer.crossoverInfoFir",
            &[
                ("bands", &bands),
                ("taps", &taps),
                ("latency", &format!("{latency:.1}")),
                ("low", &low),
            ],
        )
    } else {
        tf(
            "renderer.crossoverInfoIir",
            &[("bands", &bands), ("low", &low)],
        )
    }
}

/// The backend list the engine published, or the built-in ones
/// ([`crate::model::backends::BUILTIN_BACKENDS`]).
pub(crate) fn backend_list(available: &serde_json::Value) -> Vec<(String, String)> {
    if let Some(list) = available.as_array().filter(|l| !l.is_empty()) {
        return list
            .iter()
            .filter_map(|b| {
                let id = b.get("id").and_then(|v| v.as_str())?.to_owned();
                let label = b
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&id)
                    .to_owned();
                Some((id, label))
            })
            .collect();
    }
    crate::model::backends::BUILTIN_BACKENDS
        .iter()
        .map(|&(id, label)| (id.to_owned(), label.to_owned()))
        .collect()
}

/// `backendLabel`: the built-in names, or the raw id.
fn backend_label(id: &str) -> String {
    crate::model::backends::builtin_backend_label(id)
        .unwrap_or(id)
        .to_owned()
}

/// Which plugin a generated parameter form edits, and so where an edit goes.
#[derive(Clone, Copy)]
pub(crate) enum ParamTarget<'a> {
    Backend(&'a str),
    Generator(&'a str),
    Phantom,
}

impl<'a> ParamTarget<'a> {
    /// Keeps the controls of two plugins apart in egui's id space.
    fn salt(&self) -> (&'static str, &'a str) {
        match *self {
            ParamTarget::Backend(id) => ("backend", id),
            ParamTarget::Generator(id) => ("generator", id),
            ParamTarget::Phantom => ("phantom", ""),
        }
    }
}

/// The label of a declared parameter: the translation of the `i18nKey` it
/// declares, else the Studio's own `backendParam.<key>`, else the English
/// label the schema carries.
fn param_label(key: &str, spec: &serde_json::Value) -> String {
    spec.get("i18nKey")
        .and_then(|v| v.as_str())
        .and_then(crate::i18n::lookup)
        .or_else(|| crate::i18n::lookup(&format!("backendParam.{key}")))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            spec.get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(key)
                .to_owned()
        })
}

/// A numeric parameter's readout: as many decimals as its step means
/// (`0.01` → 2, `0.5` → 1, `10` → 0, at most 3), then its unit.
fn format_param_value(value: f32, step: f64, unit: &str) -> String {
    let decimals = if step > 0.0 {
        (-step.log10().floor()).clamp(0.0, 3.0) as usize
    } else {
        2
    };
    let text = format!("{value:.decimals$}");
    if unit.is_empty() {
        text
    } else {
        format!("{text} {unit}")
    }
}

/// `setBackendInfoModalOpen`: the generic intro, then a paragraph on the
/// selected backend when there is one to say (`help.backend.<id>`).
fn backend_overlay(selection: &str, backends: &[(String, String)]) -> help::Overlay {
    let mut overlay = help::Overlay::info("backend");
    let id = selection.trim();
    if let Some(specific) = crate::i18n::lookup(&format!("help.backend.{id}")) {
        let label = backends
            .iter()
            .find(|(value, _)| value == id)
            .map_or(id, |(_, label)| label.as_str());
        overlay.body = format!(
            "{}<br><br><strong>{label}</strong><br>{specific}",
            overlay.body
        );
    }
    overlay
}

fn param_help(key: &str, spec: &serde_json::Value) -> Option<String> {
    if let Some(translated) = crate::i18n::lookup(&format!("backendParamHelp.{key}")) {
        return Some(translated.to_owned());
    }
    spec.get("help")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
}

fn option_label(key: &str, value: &str, option: &serde_json::Value) -> String {
    let translated = t(&format!("backendParamOption.{key}.{value}"));
    if translated != format!("backendParamOption.{key}.{value}") {
        return translated.to_owned();
    }
    option
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or(value)
        .to_owned()
}

/// `renderVbapStatus`: the engine's recompute state, the error it reported, or
/// our own silence timeout — a flag in the model, said here in the user's
/// language. `None` while nothing has happened yet.
fn vbap_status(
    error: &Option<String>,
    recomputing: Option<bool>,
    timed_out: bool,
) -> Option<(String, egui::Color32)> {
    match (error, recomputing, timed_out) {
        (Some(message), _, _) => Some((message.clone(), theme::ERROR)),
        (None, _, true) => Some((t("vbap.status.noAck").to_owned(), theme::ERROR)),
        (None, Some(true), _) => Some((t("vbap.status.computing").to_owned(), theme::WARN)),
        (None, Some(false), _) => Some((t("vbap.status.ready").to_owned(), theme::OK)),
        (None, None, _) => None,
    }
}

#[cfg(test)]
mod tab_tests {
    use super::*;

    /// A tab is offered only for a stage the path renders through: one stage
    /// leaves no choice and shows its own groups whatever tab was kept, a
    /// room into the ears offers both and honours the one chosen.
    #[test]
    fn a_tab_is_drawn_only_for_a_stage_that_renders() {
        for chosen in [RendererTab::Renderer, RendererTab::Binaural] {
            assert_eq!(
                chosen.on_path(RenderPath::Speakers),
                (RendererTab::Renderer, false)
            );
            assert_eq!(
                chosen.on_path(RenderPath::Direct),
                (RendererTab::Binaural, false)
            );
            assert_eq!(chosen.on_path(RenderPath::VirtualRoom), (chosen, true));
            assert_eq!(chosen.on_path(RenderPath::MeasuredRoom), (chosen, true));
        }
    }
}

#[cfg(test)]
mod path_draft_tests {
    use super::*;
    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }
    }
    fn frame(
        ctx: &egui::Context,
        drafts: &mut BackendPathDrafts,
        backend: &str,
        epoch: u64,
        source: &str,
        focus: bool,
        events: Vec<egui::Event>,
    ) -> Vec<(String, String)> {
        let mut sent = Vec::new();
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                drafts.forget_retired(ui.ctx());
                for name in ["first", "second"] {
                    let id = ("backend-file", backend, name, epoch);
                    if focus && name == "first" {
                        // A draft never discarded: its widget's identity.
                        let widget = crate::ui::text_draft::TextDraft::default().widget_id(ui, id);
                        ui.memory_mut(|memory| memory.request_focus(widget));
                    }
                    if let Some(value) = drafts
                        .field(ui.make_persistent_id(id), epoch, ctx.cumulative_frame_nr())
                        .show(ui, id, source, "", 160.0, true)
                    {
                        sent.push((name.to_owned(), value));
                    }
                }
            },
        );
        output.textures_delta.clear();
        sent
    }
    #[test]
    fn two_file_fields_keep_typing_across_echoes_and_only_commit_the_edited_field() {
        let ctx = egui::Context::default();
        let mut drafts = BackendPathDrafts::default();
        frame(&ctx, &mut drafts, "backend", 0, "old.lua", true, vec![]);
        assert!(
            frame(
                &ctx,
                &mut drafts,
                "backend",
                0,
                "old.lua",
                false,
                vec![egui::Event::Paste("中é".into())]
            )
            .is_empty()
        );
        assert!(frame(&ctx, &mut drafts, "backend", 0, "server.lua", false, vec![]).is_empty());
        let sent = frame(
            &ctx,
            &mut drafts,
            "backend",
            0,
            "server.lua",
            false,
            vec![key(egui::Key::Enter)],
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "first");
        assert!(sent[0].1.contains("中é"));
        assert!(frame(&ctx, &mut drafts, "backend", 0, &sent[0].1, false, vec![]).is_empty());
    }
    #[test]
    fn invalidated_profile_context_discards_typing_even_with_the_same_field_and_epoch() {
        let ctx = egui::Context::default();
        let mut drafts = BackendPathDrafts::default();
        frame(
            &ctx,
            &mut drafts,
            "backend",
            0,
            "profile-a.lua",
            true,
            vec![],
        );
        frame(
            &ctx,
            &mut drafts,
            "backend",
            0,
            "profile-a.lua",
            false,
            vec![egui::Event::Paste("old draft".into())],
        );
        // The application ends the context when its draft scope is left. The renderer
        // may keep exactly the same backend/key/transport epoch in profile B.
        drafts.discard_context();
        assert!(
            frame(
                &ctx,
                &mut drafts,
                "backend",
                0,
                "profile-b.lua",
                false,
                vec![key(egui::Key::Enter)]
            )
            .is_empty()
        );
    }
    /// egui keeps a state per text widget: every field dropped (its context
    /// left, its backend or session gone, no longer shown) has its own
    /// removed, under the identity it was shown with, and a field shown
    /// again and again in one context is one widget.
    #[test]
    fn dropped_fields_leave_no_widget_state_behind() {
        use egui::TextEdit;
        let ctx = egui::Context::default();
        let mut drafts = BackendPathDrafts::default();
        let flush = |drafts: &mut BackendPathDrafts| {
            let mut output = ctx.run_ui(Default::default(), |ui| drafts.forget_retired(ui.ctx()));
            output.textures_delta.clear();
        };
        let widgets = |drafts: &BackendPathDrafts| -> Vec<egui::Id> {
            drafts
                .entries
                .iter()
                .flat_map(|e| e.draft.widgets())
                .collect()
        };
        let mut seen = Vec::new();
        // Forty draws in one context: the same two widgets.
        for _ in 0..40 {
            frame(&ctx, &mut drafts, "backend", 0, "a.lua", true, vec![]);
        }
        let first = widgets(&drafts);
        assert_eq!(first.len(), 2);
        assert!(
            first
                .iter()
                .all(|id| TextEdit::load_state(&ctx, *id).is_some())
        );
        seen.extend(first.clone());
        // The context is left, twenty times, a field typed into each time.
        for _ in 0..20 {
            drafts.discard_context();
            frame(&ctx, &mut drafts, "backend", 0, "a.lua", true, vec![]);
            frame(
                &ctx,
                &mut drafts,
                "backend",
                0,
                "a.lua",
                false,
                vec![egui::Event::Text("x".into())],
            );
            seen.extend(widgets(&drafts));
        }
        // Another backend, another session, then nothing shown at all.
        frame(&ctx, &mut drafts, "other", 0, "a.lua", true, vec![]);
        seen.extend(widgets(&drafts));
        frame(&ctx, &mut drafts, "other", 1, "a.lua", true, vec![]);
        seen.extend(widgets(&drafts));
        let last = widgets(&drafts);
        drafts.discard_context();
        flush(&mut drafts);
        assert!(drafts.entries.is_empty() && drafts.retired.is_empty());
        assert!(seen.len() > 40);
        for id in seen {
            assert!(TextEdit::load_state(&ctx, id).is_none(), "{id:?}");
        }
        assert!(!last.is_empty());
    }

    /// A field hidden for a few frames (its section collapsed) and shown
    /// again is the widget it was: the state egui holds for it is in use,
    /// and is not removed as that of the entry dropped meanwhile.
    #[test]
    fn a_field_shown_again_keeps_its_widget_state() {
        use egui::TextEdit;
        let ctx = egui::Context::default();
        let mut drafts = BackendPathDrafts::default();
        let widgets = |drafts: &BackendPathDrafts| -> Vec<egui::Id> {
            drafts
                .entries
                .iter()
                .flat_map(|e| e.draft.widgets())
                .collect()
        };
        frame(&ctx, &mut drafts, "backend", 0, "a.lua", true, vec![]);
        let shown = widgets(&drafts);
        assert!(!shown.is_empty());
        for _ in 0..3 {
            let mut output = ctx.run_ui(Default::default(), |_| {});
            output.textures_delta.clear();
        }
        for _ in 0..3 {
            frame(&ctx, &mut drafts, "backend", 0, "a.lua", true, vec![]);
            assert_eq!(widgets(&drafts), shown);
            for id in &shown {
                assert!(TextEdit::load_state(&ctx, *id).is_some(), "{id:?}");
            }
        }
        assert!(drafts.retired.is_empty());
    }

    #[test]
    fn changed_backend_or_session_never_commits_an_old_path_and_storage_is_bounded() {
        let ctx = egui::Context::default();
        let mut drafts = BackendPathDrafts::default();
        for change_session in [false, true] {
            frame(&ctx, &mut drafts, "before", 0, "old.lua", true, vec![]);
            frame(
                &ctx,
                &mut drafts,
                "before",
                0,
                "old.lua",
                false,
                vec![egui::Event::Text("X".into())],
            );
            let (backend, epoch) = if change_session {
                ("before", 1)
            } else {
                ("after", 0)
            };
            assert!(
                frame(
                    &ctx,
                    &mut drafts,
                    backend,
                    epoch,
                    "new.lua",
                    false,
                    vec![key(egui::Key::Enter)]
                )
                .is_empty()
            );
        }
        for index in 0..30 {
            frame(
                &ctx,
                &mut drafts,
                &format!("backend-{index}"),
                1,
                "",
                false,
                vec![],
            );
            assert!(drafts.entries.len() <= 4);
        }
    }
}
