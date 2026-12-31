//! What a panel holds for one profile and has not sent yet: numbers waiting
//! for their Apply, a rate being typed, the room form, the pipe a switch
//! would bring back.
//!
//! They belong to the renderer session and profile they were made in. Another
//! one drops them all, by construction: [`ProfileEdits::follow`] starts the
//! whole value again, so a field added here is covered too. Text fields hold
//! their own draft (`ui::text_draft`) and take [`ProfileEdits::context`].

use crate::host::commands::SharedState;
use crate::host::commands::layout_io::SessionToken;

pub struct ProfileEdits {
    context: SessionToken,
    /// Target latency being typed, until Apply.
    pub latency_target: Option<f64>,
    /// The sync engine's loop settings being typed, until Apply: bandwidth,
    /// then realign threshold.
    pub sync: [Option<f64>; 2],
    /// The sample rate being typed, until it is applied or abandoned.
    pub sample_rate: Option<String>,
    /// Named-pipe path remembered while the file output is switched off.
    pub pipe_path: String,
    /// Room dimensions as the form holds them, and whether this panel is the
    /// one that last changed them.
    pub room: Option<crate::panels::room::RoomDimensions>,
    pub room_editing: bool,
    /// Settings of the parametric HRTF sources, also of those not playing.
    pub hrtf: crate::panels::binaural::ParametricHrtf,
    /// A drag or a number being typed was ended with the context: the pass it
    /// happens in is not drawn.
    skip_pass: bool,
    /// The field that had the keyboard then, until the next pass.
    refocus: Option<egui::Id>,
}

impl ProfileEdits {
    pub fn new(host: &SharedState) -> Self {
        Self::of(SessionToken::new(host))
    }

    fn of(context: SessionToken) -> Self {
        Self {
            context,
            latency_target: None,
            sync: [None; 2],
            sample_rate: None,
            pipe_path: String::new(),
            room: None,
            room_editing: false,
            hrtf: Default::default(),
            skip_pass: false,
            refocus: None,
        }
    }

    /// Called at the start of each frame, before anything is drawn: drops
    /// what was held for another renderer session or profile, and ends the
    /// drag in progress, whose next movement would carry the old value into
    /// the new profile. True when the context changed.
    ///
    /// A number field (`DragValue`) keeps what is typed in egui's memory and
    /// commits it as long as the value under it is the same, which it often
    /// is in the other profile. egui forgets the text of a field that gains
    /// the keyboard and commits that of one that lost it, so the field loses
    /// it for the pass not drawn and has it back in the next.
    pub fn follow(&mut self, host: &SharedState, ctx: &egui::Context) -> bool {
        if let Some(field) = self.refocus.take() {
            ctx.memory_mut(|memory| memory.request_focus(field));
        }
        let context = SessionToken::new(host);
        if context == self.context {
            return false;
        }
        *self = Self::of(context);
        self.refocus = ctx.memory(|memory| memory.focused());
        if let Some(field) = self.refocus {
            ctx.memory_mut(|memory| memory.surrender_focus(field));
        }
        self.skip_pass = self.refocus.is_some() || ctx.dragged_id().is_some();
        ctx.stop_dragging();
        true
    }

    /// True for the pass in which [`Self::follow`] ended a drag or took the
    /// keyboard from a field: draw nothing, egui runs the pass again. egui
    /// tells the widget it was let go in that one pass, and it would commit,
    /// or read the pointer once more.
    pub fn skip_pass(&mut self, ctx: &egui::Context) -> bool {
        let skip = std::mem::take(&mut self.skip_pass);
        if skip {
            ctx.request_discard("the profile changed during an edit");
        }
        skip
    }

    /// The renderer session and profile this frame's fields edit.
    pub fn context(&self) -> &SessionToken {
        &self.context
    }

    /// `send`, if the session and profile are still those the frame began
    /// with; the listener can announce another profile while it is drawn.
    pub fn commit<R>(&self, host: &SharedState, send: impl FnOnce() -> R) -> Option<R> {
        self.context.with_current(host, send)
    }
}

/// A host with nothing behind it, for the tests of what a view sends.
#[cfg(test)]
pub(crate) mod test_host {
    use std::sync::{Arc, Mutex};

    use crate::host::commands::{HostPaths, SharedState};
    use crate::osc::{Control, SharedLive, dispatch};

    pub fn new() -> (SharedState, SharedLive, crate::osc::Outbox) {
        let live: SharedLive = Arc::new(Mutex::new(crate::model::live::Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (tx, rx) = crate::osc::control_queue(&live.lock().unwrap());
        let host = SharedState::new(
            live.clone(),
            tx,
            "/nonexistent/omniphony-studio-test".into(),
            0,
            HostPaths::default(),
            crate::osc::OscStats::new(),
            Arc::new(|| {}),
        );
        (host, live, rx)
    }

    /// The renderer says `profile` is the one it runs.
    pub fn announce(live: &SharedLive, profile: &str) {
        dispatch::apply_event(
            &mut live.lock().unwrap(),
            crate::osc::parser::OscEvent::StateProfiles {
                value: format!(r#"{{"active":"{profile}","names":["A","B"]}}"#),
            },
        );
    }

    /// The addresses and arguments sent so far.
    pub fn sent(rx: &crate::osc::Outbox) -> Vec<String> {
        rx.try_iter()
            .map(|control| match control {
                Control::Send { address, args } => format!("{address} {args:?}"),
                other => panic!("{other:?}"),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::commands::resampling;

    fn stage(edits: &mut ProfileEdits) {
        edits.latency_target = Some(300.0);
        edits.sync = [Some(0.5), Some(20.0)];
        edits.sample_rate = Some("44100".into());
        edits.pipe_path = "/fifo-of-a".into();
        edits.room_editing = true;
    }

    /// A target typed under A waited for its Apply however long, and Apply
    /// under B sent it to B.
    #[test]
    fn what_waits_for_apply_in_one_profile_is_gone_in_another() {
        let (host, live, _rx) = test_host::new();
        test_host::announce(&live, "A");
        let mut edits = ProfileEdits::new(&host);
        stage(&mut edits);

        // The renderer repeating itself is no change.
        test_host::announce(&live, "A");
        edits.follow(&host, &egui::Context::default());
        assert_eq!(edits.latency_target, Some(300.0));
        assert_eq!(edits.pipe_path, "/fifo-of-a");

        test_host::announce(&live, "B");
        edits.follow(&host, &egui::Context::default());
        assert_eq!(edits.latency_target, None);
        assert_eq!(edits.sync, [None; 2]);
        assert_eq!(edits.sample_rate, None);
        assert_eq!(edits.pipe_path, "");
        assert!(!edits.room_editing);
    }

    /// A was left and loaded again between two frames: what was typed over
    /// its earlier values goes too.
    #[test]
    fn a_profile_left_and_loaded_again_between_two_frames_is_another_context() {
        let (host, live, _rx) = test_host::new();
        test_host::announce(&live, "A");
        let mut edits = ProfileEdits::new(&host);
        stage(&mut edits);
        test_host::announce(&live, "B");
        test_host::announce(&live, "A");
        edits.follow(&host, &egui::Context::default());
        assert_eq!(edits.latency_target, None);
    }

    /// The listener announces B after the frame began and before Apply is
    /// clicked in it.
    #[test]
    fn a_commit_is_refused_once_the_profile_changed_in_the_frame() {
        let (host, live, rx) = test_host::new();
        test_host::announce(&live, "A");
        let edits = ProfileEdits::new(&host);
        let apply = || {
            edits.commit(&host, || resampling::set_latency_target(&host, 300));
        };
        apply();
        assert_eq!(test_host::sent(&rx).len(), 1);
        test_host::announce(&live, "B");
        apply();
        assert!(test_host::sent(&rx).is_empty());
    }

    /// A number typed under A and not entered yet, over a value that is the
    /// same in B: neither the switch nor Enter gives it to B, and the field
    /// goes on taking what is typed.
    #[test]
    fn a_number_being_typed_goes_with_the_profile_it_was_typed_in() {
        let (host, live, _rx) = test_host::new();
        test_host::announce(&live, "A");
        let mut edits = ProfileEdits::new(&host);
        let ctx = egui::Context::default();
        let field = std::cell::Cell::new(None);
        // One frame over a field holding 0: the value it has after it.
        let mut run = |events: Vec<egui::Event>| {
            let mut value = 0.0;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                edits.follow(&host, ui.ctx());
                if edits.skip_pass(ui.ctx()) {
                    return;
                }
                let drag = egui::DragValue::new(&mut value).update_while_editing(false);
                field.set(Some(ui.add(drag).id));
            });
            output.textures_delta.clear();
            value
        };
        let typed = |text: &str| vec![egui::Event::Text(text.into())];
        let enter = || {
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]
        };
        run(vec![]);
        ctx.memory_mut(|memory| memory.request_focus(field.get().unwrap()));
        run(vec![]);
        run(typed("12"));
        assert_eq!(run(enter()), 12.0, "entered under A");

        ctx.memory_mut(|memory| memory.request_focus(field.get().unwrap()));
        run(vec![]);
        run(typed("34"));
        test_host::announce(&live, "B");
        assert_eq!(run(vec![]), 0.0, "the switch");
        assert_eq!(run(vec![]), 0.0, "after it");
        assert_eq!(ctx.memory(|memory| memory.focused()), field.get());
        assert_eq!(run(enter()), 0.0, "entered under B");

        ctx.memory_mut(|memory| memory.request_focus(field.get().unwrap()));
        run(vec![]);
        run(typed("56"));
        assert_eq!(run(enter()), 56.0, "typed and entered under B");
    }

    /// A slider held while another client switches: neither the switch, nor
    /// the movements after it, nor the release writes to the new profile.
    #[test]
    fn a_drag_ends_with_the_profile_it_began_in() {
        let (host, live, _rx) = test_host::new();
        test_host::announce(&live, "A");
        let mut edits = ProfileEdits::new(&host);
        let ctx = egui::Context::default();
        let mut run = |events: Vec<egui::Event>| {
            let mut seen = (false, false);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 200.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                edits.follow(&host, ui.ctx());
                if edits.skip_pass(ui.ctx()) {
                    return;
                }
                let mut value = 0.0;
                let response = ui.put(
                    egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(200.0, 20.0)),
                    egui::Slider::new(&mut value, 0.0..=100.0).show_value(false),
                );
                seen.0 |= response.changed();
                seen.1 |= response.drag_stopped();
            });
            output.textures_delta.clear();
            seen
        };
        let at = |x: f32| egui::Event::PointerMoved(egui::pos2(x, 20.0));
        let button = |x: f32, pressed: bool| egui::Event::PointerButton {
            pos: egui::pos2(x, 20.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        run(vec![at(50.0)]);
        run(vec![]);
        run(vec![button(50.0, true)]);
        assert_eq!(run(vec![at(60.0)]), (true, false), "the slider is held");

        test_host::announce(&live, "B");
        assert_eq!(run(vec![at(70.0)]), (false, false), "the switch");
        assert_eq!(run(vec![at(80.0)]), (false, false), "moved after it");
        assert_eq!(run(vec![button(80.0, false)]), (false, false), "let go");

        // The next press is a gesture of the new profile's.
        run(vec![button(80.0, true)]);
        assert_eq!(run(vec![at(90.0)]), (true, false));
    }
}
