//! The config-profile picker (`#profileRow` / `#profileNameRow`,
//! `controls/profiles.js`, host `commands/profiles.rs`).
//!
//! Pinned above the left overlay's scroll, so opening the name editor never
//! moves the viewport. The renderer is the single source of truth: every
//! mutation goes out over OSC and the row is re-populated from the
//! `/omniphony/state/profiles` echo. Nothing is applied optimistically —
//! the select shows what the renderer last said, not what was asked for.

use egui::Ui;

use crate::app::StudioSpike;
use crate::host::commands::profiles as cmd;
use crate::i18n::{t, tf};
use crate::ui::{theme, widgets};

/// View state owned by this panel, independent of the application and renderer.
#[derive(Default)]
pub struct ProfilePanel {
    editor: Option<cmd::NameEditor>,
    name: String,
    focus_name: bool,
    /// The profile to delete and the one to switch to first, as the
    /// confirmation names them.
    delete_confirm: Option<(String, String)>,
    /// A switch held back because the renderer has unsaved edits.
    switch_confirm: Option<String>,
    /// Advanced each time the name editor is opened or dropped: part of
    /// its text field's identity, so the selection, the undo history and
    /// an input-method composition of one edit never reach the next.
    name_generation: u64,
    /// The name field as egui knows it, once shown: the identity it was
    /// given where it is drawn (inside the row, not the panel).
    name_widget: Option<egui::Id>,
    /// Name fields no longer shown, whose egui state is dropped at the next
    /// draw.
    name_retired: Vec<egui::Id>,
    /// As of the last draw, an action would not be sent: nothing confirms.
    held: bool,
    /// The session and profile the name editor or the confirmation open
    /// was opened under.
    owner: Option<crate::host::commands::layout_io::DraftContext>,
    /// A name editor or a confirmation was opened in this draw.
    opened: bool,
}

impl StudioSpike {
    pub(crate) fn profiles_row(&mut self, ui: &mut Ui) {
        let snapshot = cmd::Snapshot::read(&self.host);
        // A name being typed and a question left open are of the session
        // and profile they were opened under: gone with them, whatever the
        // frame's own scope made of the change.
        if self
            .profiles
            .owner
            .as_ref()
            .is_some_and(|opened_in| !opened_in.is_current(&self.host))
        {
            self.profiles.discard_pending();
        }
        if let Some((action, Some(chosen_in))) = self.profiles.show(ui, &snapshot) {
            // The core refuses it for another session or profile (the same
            // profile name can exist on another renderer).
            cmd::apply_for(&self.host, &chosen_in, action);
        }
    }
}

impl ProfilePanel {
    /// Drop what was being typed or asked (a name, a confirmation): the
    /// session or the profile it was about is no longer the one shown.
    pub fn discard_pending(&mut self) {
        self.close_name_editor();
        self.delete_confirm = None;
        self.switch_confirm = None;
        self.owner = None;
    }

    /// The owner of what is open, forgotten once nothing is.
    fn settle_owner(&mut self) {
        if self.editor.is_none() && self.delete_confirm.is_none() && self.switch_confirm.is_none() {
            self.owner = None;
        }
    }

    fn open_name_editor(&mut self, editor: cmd::NameEditor, name: String) {
        self.close_name_editor();
        self.editor = Some(editor);
        self.name = name;
        self.focus_name = true;
        self.opened = true;
    }

    fn close_name_editor(&mut self) {
        self.editor = None;
        self.name.clear();
        self.focus_name = false;
        self.name_retired.extend(self.name_widget.take());
        self.name_generation = self.name_generation.wrapping_add(1);
    }

    /// Draw from a snapshot and return at most one user intent. The core checks
    /// it against current state before sending commands; drawing never owns I/O.
    ///
    /// The intent comes with the session and profile it was chosen under:
    /// those of the picture a name editor or a confirmation was opened
    /// from, or of this one for a choice made in one click.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        snapshot: &cmd::Snapshot,
    ) -> Option<(
        cmd::Action,
        Option<crate::host::commands::layout_io::DraftContext>,
    )> {
        let cmd::Snapshot {
            active,
            names,
            unsaved,
            busy,
            owner,
        } = snapshot;

        // Nothing is confirmed while an action would not be sent: the
        // name typed and the question asked stay as they are meanwhile.
        self.held = *busy;
        let mut action = None;
        let has_active = active.as_deref().is_some_and(|a| !a.is_empty());
        // The three buttons are placed first, right to left, and the list takes
        // what they leave. Sizing the list as "available minus the buttons"
        // needs the buttons' width, and the hand-written guess was ten points
        // short: the row ran past the panel at its minimum width.
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!*busy, |ui| {
                self.buttons_and_list(ui, active, names, *unsaved, has_active, &mut action);
            });
        });
        // Opened this frame, from this picture.
        let direct = action.is_some();
        if std::mem::take(&mut self.opened) {
            self.owner = owner.clone();
        }
        self.name_editor(ui, names, *unsaved, &mut action);
        self.delete_modal(ui, names, &mut action);
        self.switch_modal(ui, active.as_deref(), names, &mut action);
        let chosen_in = if direct {
            owner.clone()
        } else {
            self.owner.clone()
        };
        self.settle_owner();
        action.map(|action| (action, chosen_in))
    }

    fn buttons_and_list(
        &mut self,
        ui: &mut Ui,
        active: &Option<String>,
        names: &[String],
        unsaved: bool,
        has_active: bool,
        action: &mut Option<cmd::Action>,
    ) {
        {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // The renderer refuses to delete the last profile, so the button
                // says so rather than letting the message be rejected silently.
                let can_delete = has_active && names.len() > 1;
                if ui
                    .add_enabled(can_delete, egui::Button::new("✕"))
                    .on_hover_text(t("profiles.delete"))
                    .clicked()
                {
                    self.delete_confirm = active.as_ref().and_then(|name| {
                        let keep = names.iter().find(|n| *n != name)?;
                        Some((name.clone(), keep.clone()))
                    });
                    self.opened = true;
                }
                if ui
                    .add_enabled(has_active, egui::Button::new("✎"))
                    .on_hover_text(t("profiles.rename"))
                    .clicked()
                    && let Some(name) = &active
                {
                    self.open_name_editor(cmd::NameEditor::Rename(name.clone()), name.clone());
                }
                if ui.button("+").on_hover_text(t("profiles.create")).clicked() {
                    self.open_name_editor(cmd::NameEditor::Create, String::new());
                }
                let label = active.clone().unwrap_or_default();
                let combo = egui::ComboBox::from_id_salt("profile-select")
                    .selected_text(label)
                    .width(ui.available_width());
                let mut picked: Option<String> = None;
                ui.add_enabled_ui(!names.is_empty(), |ui| {
                    // The list has no label to click, so its help is its
                    // hover text, as the web's `title` is.
                    combo
                        .show_ui(ui, |ui| {
                            for name in names {
                                let selected = active.as_deref() == Some(name.as_str());
                                // By its name: a press on one released on
                                // the name that took its place is no click.
                                let clicked = ui
                                    .push_id(name, |ui| {
                                        ui.selectable_label(selected, name).clicked()
                                    })
                                    .inner;
                                if clicked && !selected {
                                    picked = Some(name.clone());
                                }
                            }
                        })
                        .response
                        .on_hover_text(t("help.profiles"));
                });
                // A switch drops the unsaved edits: ask first when there are
                // some (docs/persistence-policy.md).
                if let Some(name) = picked {
                    if unsaved {
                        self.switch_confirm = Some(name);
                        self.opened = true;
                    } else {
                        *action = Some(cmd::Action::Switch(name));
                    }
                }
            });
        }
    }

    /// Switching with unsaved edits: save them into the outgoing profile,
    /// drop them, or stay.
    fn switch_modal(
        &mut self,
        ui: &mut Ui,
        active: Option<&str>,
        names: &[String],
        intent: &mut Option<cmd::Action>,
    ) {
        let Some(name) = self.switch_confirm.clone() else {
            return;
        };
        if !names.contains(&name) {
            self.switch_confirm = None;
            return;
        }
        let from = active.unwrap_or_default();
        let modal = egui::Modal::new(egui::Id::new("profile-switch-confirm"))
            .frame(widgets::modal_frame())
            .show(ui.ctx(), |ui| {
                ui.set_max_width(360.0);
                ui.label(
                    egui::RichText::new(t("profiles.switchUnsavedTitle"))
                        .size(theme::FONT_SIZE)
                        .color(theme::TEXT_STRONG),
                );
                ui.label(tf(
                    "profiles.switchUnsavedBody",
                    &[("from", from), ("to", &name)],
                ));
                ui.add_space(theme::PANEL_GAP);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let free = !self.held;
                    if ui
                        .add_enabled(free, egui::Button::new(t("profiles.saveAndSwitch")))
                        .clicked()
                    {
                        *intent = Some(cmd::Action::SaveAndSwitch(name.clone()));
                        self.switch_confirm = None;
                    }
                    if ui
                        .add_enabled(free, egui::Button::new(t("profiles.switchWithoutSaving")))
                        .clicked()
                    {
                        *intent = Some(cmd::Action::DiscardAndSwitch(name.clone()));
                        self.switch_confirm = None;
                    }
                    if ui.button(t("common.cancel")).clicked() {
                        self.switch_confirm = None;
                    }
                });
            });
        if modal.should_close() {
            self.switch_confirm = None;
        }
    }

    /// `#profileNameRow`: hidden until create or rename opens it.
    fn name_editor(
        &mut self,
        ui: &mut Ui,
        names: &[String],
        unsaved: bool,
        intent: &mut Option<cmd::Action>,
    ) {
        for id in self.name_retired.drain(..) {
            ui.data_mut(|data| data.remove::<egui::text_edit::TextEditState>(id));
        }
        let Some(action) = self.editor.clone() else {
            return;
        };
        let mut submit = false;
        let mut cancel = false;
        ui.horizontal(|ui| {
            let id = ui.make_persistent_id(("profile-name", self.name_generation));
            self.name_widget = Some(id);
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.name)
                    .id(id)
                    .hint_text(t("profiles.namePlaceholder"))
                    .font(egui::FontId::proportional(theme::FONT_SIZE))
                    .desired_width(ui.available_width() - 56.0),
            );
            if std::mem::take(&mut self.focus_name) {
                edit.request_focus();
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                // Held: the name stays, and so does the caret.
                if self.held {
                    edit.request_focus();
                } else {
                    submit = true;
                }
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                cancel = true;
            }
            if ui
                .add_enabled(!self.held, egui::Button::new("✓"))
                .on_hover_text(t("profiles.confirmName"))
                .clicked()
            {
                submit = true;
            }
            if ui.button("✕").on_hover_text(t("common.cancel")).clicked() {
                cancel = true;
            }
        });
        if cancel {
            self.close_name_editor();
            return;
        }
        if !submit {
            return;
        }
        // A new profile under a name that exists is a switch to that one,
        // which drops the unsaved edits like any other: ask first, for the
        // owner of the name typed.
        let existing = self.name.trim();
        if action == cmd::NameEditor::Create && unsaved && names.iter().any(|n| n == existing) {
            self.switch_confirm = Some(existing.to_owned());
            self.close_name_editor();
            return;
        }
        *intent = Some(cmd::Action::Submit {
            editor: action,
            name: self.name.clone(),
        });
        self.close_name_editor();
    }

    /// The web asks with `window.confirm`; a native window gets a modal that
    /// spells out the two messages the confirmation actually sends.
    fn delete_modal(&mut self, ui: &mut Ui, names: &[String], intent: &mut Option<cmd::Action>) {
        let Some((name, keep)) = self.delete_confirm.clone() else {
            return;
        };
        // The two names the dialog shows are the ones confirmed: with
        // either gone it closes, to be asked again with the profiles there
        // are, instead of naming another fallback under the pointer.
        if !names.contains(&name) || !names.contains(&keep) {
            self.delete_confirm = None;
            return;
        }
        let modal = egui::Modal::new(egui::Id::new("profile-delete-confirm"))
            .frame(widgets::modal_frame())
            .show(ui.ctx(), |ui| {
                ui.set_max_width(320.0);
                for line in tf(
                    "profiles.confirmDelete",
                    &[("name", &name), ("keep", &keep)],
                )
                .split('\n')
                {
                    if line.is_empty() {
                        ui.add_space(theme::ROW_GAP);
                    } else {
                        ui.label(line);
                    }
                }
                ui.add_space(theme::PANEL_GAP);
                ui.horizontal(|ui| {
                    if ui.button(t("common.cancel")).clicked() {
                        self.delete_confirm = None;
                    }
                    if ui
                        .add_enabled(
                            !self.held,
                            egui::Button::new(
                                egui::RichText::new(t("profiles.delete")).color(theme::ERROR),
                            ),
                        )
                        .clicked()
                    {
                        // Switch first: the renderer will not delete the profile
                        // it is running on.
                        *intent = Some(cmd::Action::Delete {
                            delete: name.clone(),
                            keep: keep.clone(),
                        });
                        self.delete_confirm = None;
                    }
                });
            });
        if modal.should_close() {
            self.delete_confirm = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(
        ctx: &egui::Context,
        panel: &mut ProfilePanel,
        snapshot: &cmd::Snapshot,
        events: Vec<egui::Event>,
    ) -> Option<cmd::Action> {
        let mut intent = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                intent = panel
                    .show(ui, snapshot)
                    .map(|(action, _)| action)
                    .or(intent.take());
            },
        );
        output.textures_delta.clear();
        intent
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

    #[test]
    fn an_isolated_panel_keeps_unicode_typing_across_echoes_and_submits_once() {
        let ctx = egui::Context::default();
        let mut panel = ProfilePanel {
            editor: Some(cmd::NameEditor::Create),
            focus_name: true,
            ..Default::default()
        };
        let mut snapshot = cmd::Snapshot::default();
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert!(
            frame(
                &ctx,
                &mut panel,
                &snapshot,
                vec![egui::Event::Text("Écoute".into())]
            )
            .is_none()
        );
        snapshot.active = Some("Existing".into());
        snapshot.names.push("Existing".into());
        assert!(
            frame(
                &ctx,
                &mut panel,
                &snapshot,
                vec![egui::Event::Paste(" 日本語".into())]
            )
            .is_none()
        );
        assert_eq!(panel.name, "Écoute 日本語");
        assert_eq!(
            frame(&ctx, &mut panel, &snapshot, vec![key(egui::Key::Enter)]),
            Some(cmd::Action::Submit {
                editor: cmd::NameEditor::Create,
                name: "Écoute 日本語".into()
            })
        );
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
    }

    /// What is being typed or asked is dropped with the session or profile
    /// it was about, and the name field shown next is another widget (no
    /// selection, history or composition of the edit before).
    #[test]
    fn a_change_of_context_drops_the_name_being_typed_and_the_confirmations() {
        let ctx = egui::Context::default();
        let snapshot = cmd::Snapshot {
            active: Some("A".into()),
            names: vec!["A".into(), "B".into()],
            ..Default::default()
        };
        let mut panel = ProfilePanel::default();
        panel.open_name_editor(cmd::NameEditor::Rename("A".into()), "A".into());
        panel.delete_confirm = Some(("A".into(), "B".into()));
        panel.switch_confirm = Some("B".into());
        let typed = vec![egui::Event::Text("x".into())];
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert!(frame(&ctx, &mut panel, &snapshot, typed).is_none());
        let generation = panel.name_generation;

        panel.discard_pending();
        assert!(panel.editor.is_none());
        assert!(panel.name.is_empty());
        assert!(panel.delete_confirm.is_none() && panel.switch_confirm.is_none());
        assert_ne!(panel.name_generation, generation);
        // Enter and a late character reach nothing.
        let late = vec![egui::Event::Text("y".into()), key(egui::Key::Enter)];
        assert!(frame(&ctx, &mut panel, &snapshot, late).is_none());
        // Opened again in the same frame the old one was last shown, the
        // field is another widget: what a composition begun in the edit of
        // before commits, and what Undo would bring back, do not reach it
        // before it has the focus of its own.
        panel.open_name_editor(cmd::NameEditor::Rename("A".into()), "A".into());
        panel.focus_name = false;
        let undo = egui::Event::Key {
            key: egui::Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        let late = vec![
            egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
            egui::Event::Text("y".into()),
            undo,
            key(egui::Key::Enter),
        ];
        assert!(frame(&ctx, &mut panel, &snapshot, late).is_none());
        assert_eq!(panel.name, "A");
        assert!(panel.editor.is_some());
    }

    /// The name field's egui state goes with the field, under the identity
    /// it was drawn with (inside the row): opening and closing the editor
    /// leaves none behind.
    #[test]
    fn closed_name_editors_leave_no_widget_state_behind() {
        let ctx = egui::Context::default();
        let mut panel = ProfilePanel::default();
        let snapshot = cmd::Snapshot {
            active: Some("A".into()),
            names: vec!["A".into(), "B".into()],
            ..Default::default()
        };
        let mut shown = Vec::new();
        for _ in 0..20 {
            panel.open_name_editor(cmd::NameEditor::Create, String::new());
            frame(&ctx, &mut panel, &snapshot, vec![]);
            frame(
                &ctx,
                &mut panel,
                &snapshot,
                vec![egui::Event::Text("n".into())],
            );
            let id = panel.name_widget.expect("drawn");
            assert!(egui::TextEdit::load_state(&ctx, id).is_some());
            shown.push(id);
            panel.discard_pending();
        }
        frame(&ctx, &mut panel, &snapshot, vec![]);
        shown.dedup();
        assert_eq!(shown.len(), 20);
        for id in shown {
            assert!(egui::TextEdit::load_state(&ctx, id).is_none(), "{id:?}");
        }
        assert!(panel.name_retired.is_empty());
    }

    /// While an action would not be sent (`Snapshot::busy`), confirming
    /// does nothing and loses nothing: the name typed is kept, and
    /// submitted once actions are sent again.
    #[test]
    fn a_name_confirmed_while_actions_are_held_is_kept_and_submitted_after() {
        let ctx = egui::Context::default();
        let mut panel = ProfilePanel {
            editor: Some(cmd::NameEditor::Create),
            focus_name: true,
            ..Default::default()
        };
        let mut snapshot = cmd::Snapshot {
            active: Some("A".into()),
            names: vec!["A".into()],
            busy: true,
            ..Default::default()
        };
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        let typed = vec![egui::Event::Text("Night".into())];
        assert!(frame(&ctx, &mut panel, &snapshot, typed).is_none());
        for _ in 0..2 {
            assert!(frame(&ctx, &mut panel, &snapshot, vec![key(egui::Key::Enter)]).is_none());
            assert_eq!(panel.editor, Some(cmd::NameEditor::Create));
            assert_eq!(panel.name, "Night");
        }
        snapshot.busy = false;
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert_eq!(
            frame(&ctx, &mut panel, &snapshot, vec![key(egui::Key::Enter)]),
            Some(cmd::Action::Submit {
                editor: cmd::NameEditor::Create,
                name: "Night".into()
            })
        );
    }

    /// What is confirmed is confirmed for the session and profile its
    /// editor or question was opened under, whatever the picture shows by
    /// then: the application has it refused for another.
    #[test]
    fn an_intent_is_owned_by_the_picture_it_was_opened_from() {
        use crate::host::commands::layout_io::DraftContext;
        let (under_a, under_b) = (DraftContext::detached(1), DraftContext::detached(2));
        assert_ne!(under_a, under_b);
        let ctx = egui::Context::default();
        let mut panel = ProfilePanel::default();
        let mut snapshot = cmd::Snapshot {
            active: Some("A".into()),
            names: vec!["A".into(), "B".into()],
            owner: Some(under_a.clone()),
            ..Default::default()
        };
        let run = |panel: &mut ProfilePanel, snapshot: &cmd::Snapshot, events| {
            let mut intent = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| intent = panel.show(ui, snapshot).or(intent.take()),
            );
            output.textures_delta.clear();
            intent
        };
        // Opened from A's picture.
        panel.open_name_editor(cmd::NameEditor::Create, String::new());
        assert!(run(&mut panel, &snapshot, vec![]).is_none());
        assert_eq!(panel.owner, Some(under_a.clone()));
        let typed = vec![egui::Event::Text("Night".into())];
        assert!(run(&mut panel, &snapshot, typed).is_none());
        // The picture is B's by the time Enter is pressed.
        snapshot.active = Some("B".into());
        snapshot.owner = Some(under_b.clone());
        let (action, chosen_in) =
            run(&mut panel, &snapshot, vec![key(egui::Key::Enter)]).expect("the name is submitted");
        assert!(matches!(action, cmd::Action::Submit { .. }));
        assert_eq!(chosen_in, Some(under_a));
        assert_eq!(panel.owner, None, "nothing is open any more");
        // The next one opened is of the picture it is opened from.
        panel.open_name_editor(cmd::NameEditor::Create, String::new());
        assert!(run(&mut panel, &snapshot, vec![]).is_none());
        assert_eq!(panel.owner, Some(under_b));
        panel.discard_pending();
        assert_eq!(panel.owner, None);
    }

    /// The confirmation names the profile switched to: with that one gone
    /// it closes instead of being confirmed for another, and one opened
    /// again names the profiles there are.
    #[test]
    fn a_delete_confirmation_closes_when_the_fallback_it_named_is_gone() {
        let ctx = egui::Context::default();
        let mut panel = ProfilePanel {
            delete_confirm: Some(("A".into(), "B".into())),
            ..Default::default()
        };
        let mut snapshot = cmd::Snapshot {
            active: Some("A".into()),
            names: vec!["A".into(), "AA".into(), "B".into()],
            ..Default::default()
        };
        // Another profile announced ahead of the fallback changes nothing.
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert_eq!(panel.delete_confirm, Some(("A".into(), "B".into())));
        snapshot.names = vec!["A".into(), "AA".into()];
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert!(panel.delete_confirm.is_none());
    }

    /// Creating under a name that exists switches to that profile: with
    /// unsaved edits it is asked like a switch from the list, not sent.
    #[test]
    fn a_new_profile_under_an_existing_name_asks_before_dropping_unsaved_edits() {
        let ctx = egui::Context::default();
        let mut snapshot = cmd::Snapshot {
            active: Some("A".into()),
            names: vec!["A".into(), "B".into()],
            unsaved: true,
            ..Default::default()
        };
        let enter = || vec![key(egui::Key::Enter)];
        let mut panel = ProfilePanel::default();
        panel.open_name_editor(cmd::NameEditor::Create, " B ".into());
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert!(frame(&ctx, &mut panel, &snapshot, enter()).is_none());
        assert_eq!(panel.switch_confirm.as_deref(), Some("B"));
        assert!(panel.editor.is_none());

        // With nothing unsaved, and for a name that is new, it is sent.
        snapshot.unsaved = false;
        for name in ["B", "C"] {
            let mut panel = ProfilePanel::default();
            panel.open_name_editor(cmd::NameEditor::Create, name.into());
            assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
            assert!(matches!(
                frame(&ctx, &mut panel, &snapshot, enter()),
                Some(cmd::Action::Submit { .. })
            ));
        }
        snapshot.unsaved = true;
        let mut panel = ProfilePanel::default();
        panel.open_name_editor(cmd::NameEditor::Create, "C".into());
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert!(matches!(
            frame(&ctx, &mut panel, &snapshot, enter()),
            Some(cmd::Action::Submit { .. })
        ));
    }

    #[test]
    fn escape_cancels_without_intent_and_removed_profiles_close_confirmation() {
        let ctx = egui::Context::default();
        let mut panel = ProfilePanel {
            editor: Some(cmd::NameEditor::Create),
            name: "Draft".into(),
            focus_name: true,
            delete_confirm: Some(("Removed".into(), "B".into())),
            switch_confirm: None,
            name_generation: 0,
            name_widget: None,
            name_retired: Vec::new(),
            held: false,
            owner: None,
            opened: false,
        };
        let snapshot = cmd::Snapshot {
            active: Some("A".into()),
            names: vec!["A".into(), "B".into()],
            ..Default::default()
        };
        assert!(frame(&ctx, &mut panel, &snapshot, vec![]).is_none());
        assert!(panel.delete_confirm.is_none());
        assert!(frame(&ctx, &mut panel, &snapshot, vec![key(egui::Key::Escape)]).is_none());
        assert!(panel.editor.is_none());
    }
}
