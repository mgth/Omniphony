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
    /// The context the drafts alive were typed in: the one a commit is
    /// validated against.
    pub fn context(&self) -> Option<&C> {
        self.context.as_ref()
    }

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
    /// The widget last shown, whether or not a draft is still attached to
    /// it: what egui keeps a state for.
    shown: Option<Id>,
    /// Advanced by each [`discard`](Self::discard): part of the widget's
    /// identity, so the field shown after one is another widget to egui.
    generation: u64,
    /// The widget a discard left behind, whose egui state is dropped the
    /// next time the field is shown.
    retired: Option<Id>,
    last_frame: Option<u64>,
    text: String,
    original: String,
    active: bool,
    /// Something was typed since the text was last taken from the source.
    edited: bool,
    invalid: bool,
    /// The values this field committed and the source has not shown yet,
    /// in order: the renderer's answer to one is this field's own edit
    /// coming back, not a value from elsewhere.
    submitted: std::collections::VecDeque<String>,
}

/// How many committed values a field waits an answer for; the oldest is
/// given up beyond.
const SUBMITTED_MAX: usize = 8;

/// How a draft is finished.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Finish {
    /// Enter or leaving the field commits.
    BlurOrEnter,
    /// Enter commits; leaving the field abandons the edit.
    EnterOnly,
}

/// Forget the gesture in progress, of the pointer and of the keyboard: a
/// press made on the picture of one session or profile is not completed on
/// another's, and neither is a focus taken or a menu opened there. Called before
/// egui reads `raw_input`, whose own button events are of the same
/// gesture and go with it; the release that follows clicks nothing, and a
/// drag ends where it was. The pointer stays where it is (hover, wheel).
pub fn forget_gesture(ctx: &egui::Context, raw_input: &mut egui::RawInput) {
    let at = ctx.input(|input| input.pointer.latest_pos());
    ctx.input_mut(|input| input.pointer = Default::default());
    ctx.stop_dragging();
    // The keyboard's gesture too: a control focused on the picture of
    // before, or an option of a menu left open on it, is not activated by
    // a key read on this one.
    ctx.memory_mut(|memory| {
        if let Some(focused) = memory.focused() {
            memory.surrender_focus(focused);
        }
    });
    egui::Popup::close_all(ctx);
    // Nor is what came with the change: a button, a key (Tab then Space
    // would focus and activate in one frame), text (for a field a Tab of
    // before hands the focus to) or an assistive action, all aimed at the
    // picture of before.
    raw_input.events.retain(|event| {
        !matches!(
            event,
            egui::Event::PointerButton { .. }
                | egui::Event::Key { pressed: true, .. }
                | egui::Event::Text(_)
                | egui::Event::Paste(_)
                | egui::Event::Ime(_)
                | egui::Event::AccessKitActionRequest(_)
        )
    });
    if let Some(at) = at {
        raw_input.events.insert(0, egui::Event::PointerMoved(at));
    }
}

/// Give up the keyboard focus, inside the frame that follows
/// [`forget_gesture`]: at its start, because egui applies there a focus
/// change asked the frame before (Shift+Tab under the picture of before),
/// which giving it up ahead of the frame does not cancel; and at its end,
/// because a Tab of before hands the focus to the first control drawn. No
/// control then holds a focus it was not given on the picture shown.
pub fn forget_focus(ctx: &egui::Context) {
    ctx.memory_mut(|memory| {
        if let Some(focused) = memory.focused() {
            memory.surrender_focus(focused);
        }
    });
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
    /// A structural action invalidates the entity this text belonged to.
    /// The field shown next is another widget to egui (its identity carries
    /// the draft's generation): the focus, the selection, an input-method
    /// composition in progress and the undo history all stay with the one
    /// of before, so nothing typed or being composed for the old entity can
    /// land in the new one.
    pub fn discard(&mut self) {
        self.target = None;
        if let Some(id) = self.shown.take() {
            self.retired.get_or_insert(id);
        }
        self.generation = self.generation.wrapping_add(1);
        self.forget();
    }

    /// The identities egui knows this draft's widgets under: the one shown
    /// and the one a discard left behind, for an owner that drops the draft
    /// and has their state removed.
    pub fn widgets(&self) -> impl Iterator<Item = Id> + use<> {
        self.shown.into_iter().chain(self.retired)
    }

    /// Drop the draft, the widget staying the same one (it was disabled or
    /// hidden: egui already took its focus).
    fn forget(&mut self) {
        self.target = None;
        self.active = false;
        self.edited = false;
        self.invalid = false;
        self.submitted.clear();
    }

    /// The identity of the field's widget for `key`, as [`show`](Self::show)
    /// gives it: to focus it from outside.
    pub fn widget_id(&self, ui: &Ui, key: impl std::hash::Hash + std::fmt::Debug) -> Id {
        ui.make_persistent_id((key, self.generation))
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
        self.show_as(
            ui,
            key,
            source,
            hint,
            width,
            allow_empty,
            Finish::BlurOrEnter,
            None,
        )
    }

    /// A field that only Enter commits: leaving it abandons what was typed,
    /// and it shows the source again. Empty text is committed as such.
    pub fn show_enter_only(
        &mut self,
        ui: &mut Ui,
        key: impl std::hash::Hash + std::fmt::Debug,
        source: &str,
        width: f32,
        font: egui::FontId,
    ) -> Option<String> {
        self.show_as(
            ui,
            key,
            source,
            "",
            width,
            true,
            Finish::EnterOnly,
            Some(font),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn show_as(
        &mut self,
        ui: &mut Ui,
        key: impl std::hash::Hash + std::fmt::Debug,
        source: &str,
        hint: &str,
        width: f32,
        allow_empty: bool,
        finish: Finish,
        font: Option<egui::FontId>,
    ) -> Option<String> {
        if !ui.is_enabled() {
            // Disabling a text edit surrenders focus. It is not a user commit
            // (e.g. disconnect or a frozen layout while text was being typed).
            self.forget();
            self.reset(source);
        }
        let frame = ui.ctx().cumulative_frame_nr();
        if self
            .last_frame
            .is_some_and(|last| frame > last.saturating_add(1))
        {
            self.forget();
        }
        self.last_frame = Some(frame);
        if let Some(retired) = self.retired.take() {
            // The widget of before a discard is not shown again: its state
            // (history, selection, composition) goes with it.
            ui.data_mut(|data| data.remove::<egui::text_edit::TextEditState>(retired));
        }
        let id = self.widget_id(ui, key);
        if let Some(before) = self.shown.replace(id).filter(|before| *before != id) {
            // Shown under another key: the widget of before is gone too.
            ui.data_mut(|data| data.remove::<egui::text_edit::TextEditState>(before));
        }
        if self.target != Some(id) {
            // Taken up anew (first shown, after a discard, or in place of
            // another field this draft served): whatever history egui holds
            // under this identity is of text this draft never showed.
            forget_edit_history(ui.ctx(), id);
            self.target = Some(id);
            self.submitted.clear();
            self.reset(source);
        } else if !self.active {
            self.acknowledged(source);
            self.reset(source);
        } else if !self.edited && self.original != source {
            // Focused and nothing typed: the field still shows the source,
            // which changed underneath (the values of a profile arrive after
            // its announcement). What is edited from here, and what Undo
            // goes back to, is the value shown now, not the one of before.
            // Unless the change is the answer to what this very field
            // committed: the history is then the user's own, and Undo
            // still goes back to the value of before the edit.
            if !self.acknowledged(source) {
                forget_edit_history(ui.ctx(), id);
            }
            self.reset(source);
            self.active = true;
        }
        let mut edit = TextEdit::singleline(&mut self.text)
            .id(id)
            .desired_width(width)
            .hint_text(hint);
        if let Some(font) = font {
            edit = edit.font(font);
        }
        let response = ui.add(edit);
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
            self.edited = true;
            self.invalid = false;
        }
        if finish == Finish::EnterOnly
            && response.lost_focus()
            && !ui.input(|i| i.key_pressed(Key::Enter))
        {
            self.reset(source);
            return None;
        }
        let mut committed = None;
        if response.lost_focus() && self.active {
            let value = self.text.trim();
            if !allow_empty && value.is_empty() {
                self.invalid = true;
            } else {
                // An untouched field must not overwrite an external update.
                // Nor should an echo of this same value send it a second time.
                // What was typed is committed also when it spells the value
                // the field was opened on, if the source moved away from it
                // meanwhile.
                if value != source.trim() && (self.edited || value != self.original.trim()) {
                    committed = Some(value.to_owned());
                    // Bounded: a write that is refused, or one the
                    // source never shows, gets no answer to retire it.
                    if self.submitted.len() >= SUBMITTED_MAX {
                        self.submitted.pop_front();
                    }
                    self.submitted.push_back(value.to_owned());
                }
                self.active = false;
                self.edited = false;
                self.invalid = false;
            }
        }
        if self.invalid {
            ui.colored_label(super::theme::ERROR, crate::i18n::t("common.valueRequired"));
        }
        committed
    }

    /// What was just committed is an action (a path to add to a list), not
    /// a value the source will show: there is no answer to wait for.
    pub fn committed_an_action(&mut self) {
        self.submitted.clear();
    }

    /// Whether a source that moved shows a value this field committed.
    /// The answer to one ends the wait for it and for the ones before it,
    /// the later ones being still to come; any other value ends them all.
    fn acknowledged(&mut self, source: &str) -> bool {
        if self.original == source {
            return false;
        }
        match self.submitted.iter().position(|sent| sent == source.trim()) {
            Some(at) => {
                self.submitted.drain(..=at);
                true
            }
            None => {
                self.submitted.clear();
                false
            }
        }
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
        self.edited = false;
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
                    let id = draft.widget_id(ui, target);
                    ui.memory_mut(|m| m.request_focus(id));
                }
                commit = draft.show(ui, target, source, "", 170.0, false);
            },
        );
        output.textures_delta.clear();
        commit
    }

    /// A press forgotten (the session or profile changed under it) is not
    /// a click when released, on the same place and the same widget; the
    /// next whole gesture is one.
    #[test]
    fn a_press_forgotten_is_no_click_when_released() {
        fn run(ctx: &egui::Context, events: Vec<egui::Event>, rect: &mut egui::Rect) -> bool {
            let mut clicked = false;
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
                    let response = ui.button("Device");
                    *rect = response.rect;
                    clicked = response.clicked();
                },
            );
            output.textures_delta.clear();
            clicked
        }
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        for forget in [false, true] {
            let ctx = egui::Context::default();
            let mut rect = egui::Rect::NOTHING;
            assert!(!run(&ctx, vec![], &mut rect));
            let at = rect.center();
            assert!(!run(&ctx, vec![egui::Event::PointerMoved(at)], &mut rect));
            assert!(!run(&ctx, vec![button(at, true)], &mut rect));
            let mut released = egui::RawInput {
                events: vec![button(at, false)],
                ..Default::default()
            };
            if forget {
                forget_gesture(&ctx, &mut released);
                // The pointer is still where it was.
                assert_eq!(released.events, vec![egui::Event::PointerMoved(at)]);
            }
            assert_eq!(run(&ctx, released.events, &mut rect), !forget);
            if forget {
                // The physical release, read by the next frame, clicks
                // nothing either; nor does a press that came with the
                // change, released later.
                assert!(!run(&ctx, vec![button(at, false)], &mut rect));
                let mut pressed = egui::RawInput {
                    events: vec![button(at, true)],
                    ..Default::default()
                };
                forget_gesture(&ctx, &mut pressed);
                assert!(!run(&ctx, pressed.events, &mut rect));
                assert!(!run(&ctx, vec![button(at, false)], &mut rect));
            }
            // A gesture made whole afterwards is a click again.
            assert!(!run(&ctx, vec![button(at, true)], &mut rect));
            assert!(run(&ctx, vec![button(at, false)], &mut rect));
        }
    }

    /// The keyboard's gesture goes with the pointer's: a control focused
    /// before is not activated by a key read after, and a menu opened
    /// before offers nothing after.
    #[test]
    fn a_key_after_the_gesture_is_forgotten_activates_nothing() {
        fn run(ctx: &egui::Context, input: egui::RawInput, focus: bool) -> (bool, egui::Rect) {
            let mut clicked = false;
            let mut menu = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 300.0),
                    )),
                    ..input
                },
                |ui| {
                    let response = ui.button("Remove");
                    if focus {
                        response.request_focus();
                    }
                    clicked = response.clicked();
                    menu = ui
                        .menu_button("Device", |ui| ui.button("hw:A"))
                        .response
                        .rect;
                },
            );
            output.textures_delta.clear();
            (clicked, menu)
        }
        let events = |events| egui::RawInput {
            events,
            ..Default::default()
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        for forget in [false, true] {
            let ctx = egui::Context::default();
            run(&ctx, events(vec![]), true);
            run(&ctx, events(vec![]), false);
            let mut space = events(vec![key(Key::Space)]);
            if forget {
                forget_gesture(&ctx, &mut space);
            }
            assert_eq!(run(&ctx, space, false).0, !forget);
            // Nor does the key pressed next: the focus went with it.
            assert_eq!(run(&ctx, events(vec![key(Key::Space)]), false).0, !forget);

            // A menu opened by a whole click, then the change.
            let (_, menu) = run(&ctx, events(vec![]), false);
            let at = menu.center();
            run(&ctx, events(vec![egui::Event::PointerMoved(at)]), false);
            run(&ctx, events(vec![button(at, true)]), false);
            run(&ctx, events(vec![button(at, false)]), false);
            assert!(egui::Popup::is_any_open(&ctx));
            let mut next = events(vec![]);
            if forget {
                forget_gesture(&ctx, &mut next);
            }
            run(&ctx, next, false);
            assert_eq!(egui::Popup::is_any_open(&ctx), !forget);
        }
    }

    /// A focus change asked under the picture of before (Shift+Tab, which
    /// egui applies a frame later) does not survive the change either: the
    /// control it named is not focused on the picture of after, and Space
    /// activates nothing.
    #[test]
    fn a_focus_change_still_to_come_is_forgotten_with_the_gesture() {
        fn run(ctx: &egui::Context, input: egui::RawInput, focus: bool, forget: bool) -> bool {
            let mut clicked = false;
            let mut output = ctx.run_ui(input, |ui| {
                if forget {
                    forget_focus(ui.ctx());
                }
                clicked |= ui.button("Edit").clicked();
                let second = ui.button("Remove");
                if focus {
                    second.request_focus();
                }
                clicked |= second.clicked();
                if forget {
                    forget_focus(ui.ctx());
                }
            });
            output.textures_delta.clear();
            clicked
        }
        let events = |events| egui::RawInput {
            events,
            ..Default::default()
        };
        let back = || egui::Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        };
        for forget in [false, true] {
            let ctx = egui::Context::default();
            run(&ctx, events(vec![]), true, false);
            run(&ctx, events(vec![]), false, false);
            // Asked under the picture of before, applied by the next frame.
            assert!(!run(&ctx, events(vec![back()]), false, false));
            let mut changed = events(vec![]);
            if forget {
                forget_gesture(&ctx, &mut changed);
            }
            assert!(!run(&ctx, changed, false, forget));
            assert_eq!(
                run(&ctx, events(vec![key(Key::Space)]), false, false),
                !forget
            );
        }
    }

    /// A field whose commits get no answer does not keep them all.
    #[test]
    fn the_commits_awaited_are_bounded() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        let typed = |text: &str| vec![egui::Event::Text(text.into())];
        for _ in 0..3 * SUBMITTED_MAX {
            frame(&ctx, &mut draft, 0, "", true, vec![]);
            frame(&ctx, &mut draft, 0, "", false, typed("x"));
            assert!(frame(&ctx, &mut draft, 0, "", false, vec![key(Key::Enter)]).is_some());
        }
        assert_eq!(draft.submitted.len(), SUBMITTED_MAX);
    }

    /// Two values committed before either answer: each answer is the
    /// field's own, in order; a value from elsewhere ends the wait for all.
    #[test]
    fn each_outstanding_commit_is_acknowledged_in_order() {
        let waiting = || TextDraft {
            original: "Left".to_owned(),
            submitted: ["Leftx".to_owned(), "Leftz".to_owned()].into(),
            ..Default::default()
        };
        let mut draft = waiting();
        assert!(!draft.acknowledged("Left"));
        assert!(draft.acknowledged("Leftx"));
        draft.original = "Leftx".to_owned();
        assert!(draft.acknowledged("Leftz"));
        assert!(draft.submitted.is_empty());
        // The later answer alone answers the earlier one too.
        let mut draft = waiting();
        assert!(draft.acknowledged("Leftz"));
        assert!(draft.submitted.is_empty());
        // An action has no answer to wait for; a value has one, but not
        // without bound.
        let mut draft = waiting();
        draft.committed_an_action();
        assert!(draft.submitted.is_empty());
        // Another value: neither is waited for any more.
        let mut draft = waiting();
        assert!(!draft.acknowledged("Sub"));
        assert!(!draft.acknowledged("Leftx"));
    }

    /// What was typed is committed when the source moved away meanwhile,
    /// also when it spells the value the field was opened on; untouched,
    /// the field sends nothing.
    #[test]
    fn typing_back_the_opening_value_commits_once_the_source_moved() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        assert!(frame(&ctx, &mut draft, 0, "48000", true, vec![]).is_none());
        let typed = |text: &str| vec![egui::Event::Text(text.into())];
        assert!(frame(&ctx, &mut draft, 0, "48000", false, typed("0")).is_none());
        assert!(
            frame(
                &ctx,
                &mut draft,
                0,
                "96000",
                false,
                vec![key(Key::Backspace)]
            )
            .is_none()
        );
        assert_eq!(
            frame(&ctx, &mut draft, 0, "96000", false, vec![key(Key::Enter)]),
            Some("48000".to_owned())
        );
        // Untouched: Enter over a source that moved sends nothing.
        let mut draft = TextDraft::default();
        assert!(frame(&ctx, &mut draft, 1, "48000", true, vec![]).is_none());
        assert!(frame(&ctx, &mut draft, 1, "96000", false, vec![key(Key::Enter)]).is_none());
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
                        let id = draft.widget_id(ui, "speaker");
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
                    let id = draft.widget_id(ui, 1usize);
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

    /// A discard leaves the old widget behind: what the keyboard or an
    /// input method still delivers for it (a composition begun under the
    /// profile of before, then its commit and Enter) reaches no field.
    #[test]
    fn a_composition_begun_before_a_discard_never_lands_in_the_field_after_it() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        frame(&ctx, &mut draft, 1, "/a/out", true, vec![]);
        let compose = vec![egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "ni".into(),
            active_range_chars: None,
        })];
        frame(&ctx, &mut draft, 1, "/a/out", false, compose);
        let before = {
            let mut id = None;
            let mut output = ctx.run_ui(Default::default(), |ui| {
                id = Some(draft.widget_id(ui, 1usize));
                draft.show(ui, 1usize, "/a/out", "", 170.0, false);
            });
            output.textures_delta.clear();
            id.unwrap()
        };
        assert!(ctx.memory(|m| m.has_focus(before)));

        draft.discard();
        let late = vec![
            egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
            egui::Event::Text("x".into()),
            key(Key::Enter),
        ];
        assert_eq!(frame(&ctx, &mut draft, 1, "/b/out", false, late), None);
        assert_eq!(draft.text, "/b/out");
        let mut after = None;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            after = Some(draft.widget_id(ui, 1usize));
            draft.show(ui, 1usize, "/b/out", "", 170.0, false);
        });
        output.textures_delta.clear();
        let after = after.unwrap();
        assert_ne!(after, before);
        assert!(!ctx.memory(|m| m.has_focus(after)));
        assert!(!ctx.memory(|m| m.has_focus(before)));
        assert!(TextEdit::load_state(&ctx, before).is_none());
        assert_eq!(draft.text, "/b/out");
    }

    /// A focused field nobody typed in still shows its source: a value that
    /// arrives after the field was taken up (a profile's values follow its
    /// announcement) replaces the one of before, Enter commits nothing, and
    /// what is typed from there is undone back to the new value.
    #[test]
    fn a_focused_field_nobody_typed_in_follows_its_source() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        let mut time = 0.0;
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
                    let id = draft.widget_id(ui, 1usize);
                    ui.memory_mut(|m| m.request_focus(id));
                }
                commit = draft.show(ui, 1usize, source, "", 170.0, false);
            });
            output.textures_delta.clear();
            commit
        };
        step(&mut draft, "/a/out", true, vec![]);
        step(&mut draft, "/a/out", false, vec![]);
        // B's value arrives while the field is focused and untouched.
        step(&mut draft, "/b/out", false, vec![]);
        assert_eq!(draft.text, "/b/out");
        step(
            &mut draft,
            "/b/out",
            false,
            vec![egui::Event::Text("X".into())],
        );
        step(&mut draft, "/b/out", false, vec![]);
        assert!(draft.text.contains('X'));
        // Typed in: an echo no longer replaces it.
        step(&mut draft, "/c/out", false, vec![]);
        assert!(draft.text.contains('X'));
        let undo = egui::Event::Key {
            key: Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        for _ in 0..3 {
            step(&mut draft, "/c/out", false, vec![undo.clone()]);
        }
        assert_eq!(draft.text, "/b/out", "Undo went back past the value shown");

        // Untouched, Enter commits nothing, whatever the source did.
        let mut draft = TextDraft::default();
        step(&mut draft, "44100", true, vec![]);
        step(&mut draft, "96000", false, vec![]);
        assert_eq!(
            step(&mut draft, "96000", false, vec![key(Key::Enter)]),
            None
        );
        assert_eq!(draft.text, "96000");
    }

    /// A field refocused before the renderer answered what it committed
    /// keeps its history when the answer comes: Undo goes back to the
    /// value of before the edit, and Enter sends it. A value from
    /// elsewhere, under the same focus, still starts the history anew.
    #[test]
    fn undo_survives_the_answer_to_the_field_s_own_commit() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        let mut time = 0.0;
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
                    let id = draft.widget_id(ui, 1usize);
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
        let typed = |text: &str| vec![egui::Event::Text(text.into())];
        for own_answer in [true, false] {
            let mut draft_ = std::mem::take(&mut draft);
            draft_.discard();
            let draft = &mut draft_;
            step(draft, "Left", true, vec![]);
            step(draft, "Left", false, vec![]);
            step(draft, "Left", false, typed("x"));
            step(draft, "Left", false, vec![]);
            assert_eq!(
                step(draft, "Left", false, vec![key(Key::Enter)]),
                Some("Leftx".to_owned())
            );
            // Refocused before the answer, nothing typed.
            step(draft, "Left", true, vec![]);
            step(draft, "Left", false, vec![]);
            let answer = if own_answer { "Leftx" } else { "Sub" };
            step(draft, answer, false, vec![]);
            step(draft, answer, false, vec![]);
            assert_eq!(draft.text, answer);
            for _ in 0..4 {
                step(draft, answer, false, vec![undo()]);
            }
            if own_answer {
                assert_eq!(draft.text, "Left", "Undo lost to the field's own answer");
                assert_eq!(
                    step(draft, answer, false, vec![key(Key::Enter)]),
                    Some("Left".to_owned())
                );
            } else {
                assert_eq!(
                    draft.text, "Sub",
                    "Undo went back past a value from elsewhere"
                );
            }
        }
    }

    /// The field only Enter commits (the sample rate): leaving it abandons
    /// the edit, Enter on a value nobody changed commits nothing, and a
    /// discard is another widget as for the other drafts.
    #[test]
    fn an_enter_only_field_commits_an_edit_on_enter_and_nothing_else() {
        let ctx = egui::Context::default();
        let mut draft = TextDraft::default();
        let step = |draft: &mut TextDraft, source: &str, focus: bool, events| {
            let mut commit = None;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                if focus {
                    let id = draft.widget_id(ui, "rate");
                    ui.memory_mut(|m| m.request_focus(id));
                }
                commit = draft.show_enter_only(
                    ui,
                    "rate",
                    source,
                    90.0,
                    egui::FontId::proportional(12.0),
                );
            });
            output.textures_delta.clear();
            commit
        };
        // Enter, nothing changed: nothing applied.
        step(&mut draft, "44100", true, vec![]);
        assert_eq!(
            step(&mut draft, "44100", false, vec![key(Key::Enter)]),
            None
        );
        // The profile of after reports another rate before anything is
        // typed: Enter still applies nothing, and not the rate of before.
        step(&mut draft, "44100", true, vec![]);
        step(&mut draft, "96000", false, vec![]);
        assert_eq!(
            step(&mut draft, "96000", false, vec![key(Key::Enter)]),
            None
        );
        assert_eq!(draft.text, "96000");
        // Typed then left: abandoned.
        step(&mut draft, "96000", true, vec![]);
        step(
            &mut draft,
            "96000",
            false,
            vec![egui::Event::Text("1".into())],
        );
        assert_eq!(step(&mut draft, "96000", false, vec![key(Key::Tab)]), None);
        step(&mut draft, "96000", false, vec![]);
        assert_eq!(draft.text, "96000");
        // Typed then Enter: applied.
        step(&mut draft, "96000", true, vec![]);
        step(
            &mut draft,
            "96000",
            false,
            vec![egui::Event::Text("1".into())],
        );
        let applied = step(&mut draft, "96000", false, vec![key(Key::Enter)]);
        assert!(applied.is_some_and(|text| text.contains('1')));
        // Typed, then the context ends: Enter applies nothing.
        step(&mut draft, "96000", true, vec![]);
        step(
            &mut draft,
            "96000",
            false,
            vec![egui::Event::Text("7".into())],
        );
        draft.discard();
        assert_eq!(
            step(&mut draft, "48000", false, vec![key(Key::Enter)]),
            None
        );
        assert_eq!(draft.text, "48000");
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
