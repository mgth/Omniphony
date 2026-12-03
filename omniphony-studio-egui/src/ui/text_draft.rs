//! Persistent view-owned drafts for fields that commit on blur or Enter.
//!
//! A temporary clone of the model loses every keystroke on the next frame.
//! Keep the draft and its original value until the edit finishes; renderer
//! echoes may update the model underneath it but never replace typing.

use egui::{Id, Key, TextEdit, Ui};

/// Tells when the context drafts were typed in (the renderer session and the
/// profile shown) is no longer the current one: their owner then discards
/// them, so that text typed for one profile is never committed to another
/// whose field has the same place and identity.
pub struct DraftScope<C> {
    context: Option<C>,
}

impl<C> Default for DraftScope<C> {
    fn default() -> Self {
        Self { context: None }
    }
}

impl<C> DraftScope<C> {
    /// Whether the context was left since the last call, taking the current
    /// one (`now`) if so. Asked once a frame, before the fields are drawn.
    pub fn left(&mut self, is_current: impl FnOnce(&C) -> bool, now: impl FnOnce() -> C) -> bool {
        if self.context.as_ref().is_some_and(is_current) {
            return false;
        }
        self.context = Some(now());
        true
    }
}

#[derive(Default)]
pub struct TextDraft {
    target: Option<Id>,
    last_frame: Option<u64>,
    text: String,
    original: String,
    active: bool,
    invalid: bool,
}

/// Forget what the text field `id` could undo or redo: egui keeps that
/// history by widget identity, so text typed for another entity would come
/// back into a field that now shows something else.
pub fn forget_edit_history(ctx: &egui::Context, id: Id) {
    if let Some(mut state) = TextEdit::load_state(ctx, id) {
        state.clear_undoer();
        state.store(ctx, id);
    }
}

impl TextDraft {
    /// A structural action invalidates the entity this text belonged to:
    /// its draft, and what Undo would bring back of it.
    pub fn discard(&mut self) {
        self.target = None;
        self.active = false;
        self.invalid = false;
    }

    /// `key` identifies the edited entity, not its current text. Changing it
    /// discards the previous entity's draft rather than committing it to the
    /// newly selected one. Empty text is valid for paths that mean "auto".
    pub fn show(
        &mut self,
        ui: &mut Ui,
        key: impl std::hash::Hash + std::fmt::Debug,
        source: &str,
        hint: &str,
        width: f32,
        allow_empty: bool,
    ) -> Option<String> {
        if !ui.is_enabled() {
            // Disabling a text edit surrenders focus. It is not a user commit
            // (e.g. disconnect or a frozen layout while text was being typed).
            self.discard();
            self.reset(source);
        }
        let frame = ui.ctx().cumulative_frame_nr();
        if self
            .last_frame
            .is_some_and(|last| frame > last.saturating_add(1))
        {
            self.discard();
        }
        self.last_frame = Some(frame);
        let id = ui.make_persistent_id(key);
        if self.target != Some(id) {
            // Taken up anew (first shown, after a discard, or in place of
            // another field this draft served): whatever history egui holds
            // under this identity is of text this draft never showed.
            forget_edit_history(ui.ctx(), id);
            self.target = Some(id);
            self.reset(source);
        } else if !self.active {
            self.reset(source);
        }
        let response = ui.add(
            TextEdit::singleline(&mut self.text)
                .id(id)
                .desired_width(width)
                .hint_text(hint),
        );
        if (response.has_focus() || response.lost_focus())
            && ui.input(|i| i.key_pressed(Key::Escape))
        {
            response.surrender_focus();
            self.reset(source);
            return None;
        }
        if !ui.is_enabled() {
            return None;
        }
        self.active |= response.has_focus() || response.changed();
        if response.changed() {
            self.invalid = false;
        }
        let mut committed = None;
        if response.lost_focus() && self.active {
            let value = self.text.trim();
            if !allow_empty && value.is_empty() {
                self.invalid = true;
            } else {
                // An untouched field must not overwrite an external update.
                // Nor should an echo of this same value send it a second time.
                if value != self.original.trim() && value != source.trim() {
                    committed = Some(value.to_owned());
                }
                self.active = false;
                self.invalid = false;
            }
        }
        if self.invalid {
            ui.colored_label(super::theme::ERROR, crate::i18n::t("common.valueRequired"));
        }
        committed
    }

    fn reset(&mut self, source: &str) {
        if self.text != source {
            self.text.clear();
            self.text.push_str(source);
        }
        if self.original != source {
            self.original.clear();
            self.original.push_str(source);
        }
        self.active = false;
        self.invalid = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: Key) -> egui::Event {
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
        draft: &mut TextDraft,
        target: usize,
        source: &str,
        focus: bool,
        events: Vec<egui::Event>,
    ) -> Option<String> {
        let mut commit = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 100.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                if focus {
                    let id = ui.make_persistent_id(target);
                    ui.memory_mut(|m| m.request_focus(id));
                }
                commit = draft.show(ui, target, source, "", 170.0, false);
            },
        );
        output.textures_delta.clear();
        commit
    }

    #[test]
    fn structural_click_discards_blur_before_the_new_entity_draws() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        let mut button = egui::Rect::NOTHING;
        let mut emitted = Vec::new();
        for frame in 0..4 {
            let events = match frame {
                1 => vec![egui::Event::Text("X".into())],
                2 => vec![
                    egui::Event::PointerMoved(button.center()),
                    egui::Event::PointerButton {
                        pos: button.center(),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: Default::default(),
                    },
                    egui::Event::PointerButton {
                        pos: button.center(),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: Default::default(),
                    },
                ],
                _ => vec![],
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let response = ui.button("Move up");
                    button = response.rect;
                    if response.clicked() {
                        emitted.push("move");
                        draft.discard();
                        return;
                    }
                    if frame == 0 {
                        let id = ui.make_persistent_id("speaker");
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    if draft
                        .show(ui, "speaker", "Speaker", "", 170.0, false)
                        .is_some()
                    {
                        emitted.push("rename");
                    }
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(emitted, ["move"]);
    }

    #[test]
    fn hiding_then_reopening_a_field_discards_an_uncommitted_draft() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        frame(&ctx, &mut draft, 1, "first", true, vec![]);
        frame(
            &ctx,
            &mut draft,
            1,
            "first",
            false,
            vec![egui::Event::Text("X".into())],
        );
        let mut output = ctx.run_ui(Default::default(), |_ui| {});
        output.textures_delta.clear();
        assert_eq!(frame(&ctx, &mut draft, 1, "second", false, vec![]), None);
        assert_eq!(draft.text, "second");
    }

    /// Two profiles show the same field (same place, same identity) with
    /// their own value: what was typed under one is not committed to the
    /// other, by Enter or by a blur, while an echo within a profile changes
    /// nothing to the typing.
    #[test]
    fn a_draft_typed_under_one_profile_is_never_committed_to_another() {
        for finish_by_blur in [false, true] {
            let ctx = egui::Context::default();
            let mut draft = TextDraft::default();
            let mut scope = DraftScope::<&str>::default();
            let mut profile = "A";
            let mut step = |draft: &mut TextDraft,
                            profile: &'static str,
                            source: &str,
                            focus: bool,
                            events: Vec<egui::Event>| {
                if scope.left(|typed_in| *typed_in == profile, || profile) {
                    draft.discard();
                }
                frame(&ctx, draft, 1, source, focus, events)
            };
            step(&mut draft, profile, "4243", true, vec![]);
            let typed = vec![egui::Event::Text("5".into())];
            assert_eq!(step(&mut draft, profile, "4243", false, typed), None);
            assert_eq!(draft.text, "42435");
            // An echo of the engine's value: the typing stays.
            assert_eq!(step(&mut draft, profile, "4243", false, vec![]), None);
            assert_eq!(draft.text, "42435");

            profile = "B";
            let finish = if finish_by_blur {
                vec![key(Key::Tab)]
            } else {
                vec![key(Key::Enter)]
            };
            assert_eq!(
                step(&mut draft, profile, "8701", false, finish),
                None,
                "A's draft reached B (blur: {finish_by_blur})"
            );
            assert_eq!(draft.text, "8701");
            assert_eq!(step(&mut draft, profile, "8701", false, vec![]), None);

            // Typed under B, it is B's.
            step(&mut draft, profile, "8701", true, vec![]);
            let typed = vec![egui::Event::Text("9".into())];
            step(&mut draft, profile, "8701", false, typed);
            assert_eq!(
                step(&mut draft, profile, "8701", false, vec![key(Key::Enter)]).as_deref(),
                Some("87019")
            );
        }
    }

    /// Undo is no way around it: the field's edit history is of the profile
    /// it was typed under, and goes with the draft.
    #[test]
    fn undo_never_brings_back_a_draft_of_another_profile() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        let mut time = 0.0;
        // Seconds apart, as typing is: egui keeps an undo point per pause.
        let mut step = |draft: &mut TextDraft, source: &str, focus, events| {
            time += 2.0;
            let mut commit = None;
            let input = egui::RawInput {
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                if focus {
                    let id = ui.make_persistent_id(1usize);
                    ui.memory_mut(|m| m.request_focus(id));
                }
                commit = draft.show(ui, 1usize, source, "", 170.0, false);
            });
            output.textures_delta.clear();
            commit
        };
        let undo = || egui::Event::Key {
            key: Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        step(&mut draft, "4243", true, vec![]);
        step(&mut draft, "4243", false, vec![]);
        step(
            &mut draft,
            "4243",
            false,
            vec![egui::Event::Text("5".into())],
        );
        step(&mut draft, "4243", false, vec![]);
        assert_eq!(draft.text, "42435");
        // Within the profile, Undo works on the typing.
        step(&mut draft, "4243", false, vec![undo()]);
        assert_eq!(draft.text, "4243");
        step(
            &mut draft,
            "4243",
            false,
            vec![egui::Event::Text("5".into())],
        );
        step(&mut draft, "4243", false, vec![]);
        assert_eq!(draft.text, "42435");

        // Another profile shows 8701 in the same field.
        draft.discard();
        step(&mut draft, "8701", false, vec![]);
        step(&mut draft, "8701", false, vec![undo()]);
        assert_eq!(
            draft.text, "8701",
            "Undo brought back the other profile's text"
        );
        assert_eq!(step(&mut draft, "8701", false, vec![undo()]), None);
        assert_eq!(step(&mut draft, "8701", false, vec![key(Key::Enter)]), None);
        assert_eq!(draft.text, "8701");

        // Nor does a draft made anew for the same field (a list of drafts
        // rebuilt for another profile) inherit what was typed in it.
        step(&mut draft, "8701", true, vec![]);
        step(
            &mut draft,
            "8701",
            false,
            vec![egui::Event::Text("9".into())],
        );
        step(&mut draft, "8701", false, vec![]);
        assert_eq!(draft.text, "87019");
        let mut fresh = TextDraft::default();
        step(&mut fresh, "1234", false, vec![]);
        step(&mut fresh, "1234", false, vec![undo()]);
        assert_eq!(fresh.text, "1234", "Undo brought back another draft's text");
    }

    #[test]
    fn disabling_a_focused_field_never_commits_its_draft() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        frame(&ctx, &mut draft, 1, "before", true, vec![]);
        frame(
            &ctx,
            &mut draft,
            1,
            "before",
            false,
            vec![egui::Event::Text("X".into())],
        );
        let mut commit = None;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            ui.disable();
            commit = draft.show(ui, 1usize, "before", "", 170.0, false);
        });
        output.textures_delta.clear();
        assert!(commit.is_none());
        assert_eq!(
            frame(&ctx, &mut draft, 1, "new connection", false, vec![]),
            None
        );
        assert_eq!(draft.text, "new connection");
    }

    #[test]
    fn typing_survives_frames_and_echoes_and_commits_once() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        frame(&ctx, &mut draft, 1, "speaker", true, vec![]);
        frame(
            &ctx,
            &mut draft,
            1,
            "speaker",
            false,
            vec![egui::Event::Text("X".into())],
        );
        let typed = draft.text.clone();
        assert!(typed.contains('X'));
        frame(&ctx, &mut draft, 1, "external", false, vec![]);
        assert_eq!(draft.text, typed);
        assert_eq!(
            frame(
                &ctx,
                &mut draft,
                1,
                "external",
                false,
                vec![key(Key::Enter)]
            ),
            Some(typed.clone())
        );
        assert_eq!(frame(&ctx, &mut draft, 1, &typed, false, vec![]), None);
    }

    #[test]
    fn escape_discards_typing_and_adopts_the_current_model() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        frame(&ctx, &mut draft, 1, "before", true, vec![]);
        frame(
            &ctx,
            &mut draft,
            1,
            "before",
            false,
            vec![egui::Event::Paste("typed".into())],
        );
        assert_eq!(
            frame(
                &ctx,
                &mut draft,
                1,
                "external",
                false,
                vec![key(Key::Escape)]
            ),
            None
        );
        assert_eq!(draft.text, "external");
    }

    #[test]
    fn switching_entities_never_commits_the_previous_draft() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        frame(&ctx, &mut draft, 1, "first", true, vec![]);
        frame(
            &ctx,
            &mut draft,
            1,
            "first",
            false,
            vec![egui::Event::Text("X".into())],
        );
        assert_eq!(frame(&ctx, &mut draft, 2, "second", false, vec![]), None);
        assert_eq!(draft.text, "second");
    }

    #[test]
    fn blur_does_not_restore_an_untouched_old_value() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        frame(&ctx, &mut draft, 1, "before", true, vec![]);
        assert_eq!(
            frame(&ctx, &mut draft, 1, "external", false, vec![key(Key::Tab)]),
            None
        );
        frame(&ctx, &mut draft, 1, "external", false, vec![]);
        assert_eq!(draft.text, "external");
    }
}
