//! A frame acts on one picture: the frontend holds the listener's gate
//! from before its toolkit reads the frame's input to after it drew
//! (`SharedState::hold_picture`). A gesture read against one session or
//! profile is then never applied to another that the renderer announced
//! in the middle of the frame, whatever the control: there is no middle.
//!
//! This is which of a frontend's callbacks ends the hold. A toolkit that
//! runs the frame's logic without drawing (a hidden window) has no draw to
//! end it; one that draws a frame in several passes ends it with the last.

use super::commands::SharedState;

/// The frame's hold on the picture, begun before the input is read.
#[derive(Default)]
pub struct FrameHold {
    /// The time of the input the hold was begun for.
    begun_for: Option<f64>,
}

impl FrameHold {
    /// Before the toolkit reads the frame's input, whose time is
    /// `input_time`.
    pub fn begin(&mut self, state: &SharedState, input_time: Option<f64>) {
        self.begun_for = input_time;
        state.hold_picture();
    }

    /// After the frame's logic. `interpreted` is the time of the input the
    /// toolkit last interpreted: the frame's own when it is being drawn,
    /// an earlier frame's (or none yet) when no draw follows, and the hold
    /// ends here.
    pub fn after_logic(&self, state: &SharedState, interpreted: f64) {
        if self.begun_for != Some(interpreted) {
            state.release_picture();
        }
    }

    /// After a draw of the frame; `again` when the toolkit will draw the
    /// same frame once more, which keeps the hold.
    pub fn after_draw(&self, state: &SharedState, again: bool) {
        if !again {
            state.release_picture();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the listener, another thread, could apply now.
    fn listener_free(state: &SharedState) -> bool {
        std::thread::scope(|scope| {
            scope
                .spawn(|| state.stats.apply_gate.try_lock().is_some())
                .join()
                .unwrap()
        })
    }

    #[test]
    fn a_drawn_frame_holds_from_its_input_to_its_last_draw() {
        let state = crate::host::commands::tests::state();
        let mut hold = FrameHold::default();
        assert!(listener_free(&state));
        hold.begin(&state, Some(1.0));
        assert!(!listener_free(&state));
        hold.after_logic(&state, 1.0);
        assert!(!listener_free(&state), "a draw follows the logic");
        hold.after_draw(&state, true);
        // The second pass of the same frame: same input, same hold.
        hold.after_logic(&state, 1.0);
        assert!(!listener_free(&state), "the frame is drawn again");
        hold.after_draw(&state, false);
        assert!(listener_free(&state));
    }

    /// Hidden, the toolkit runs the logic and interprets no input: the
    /// hold ends with the logic, whether a frame was ever drawn or not.
    #[test]
    fn logic_without_a_draw_ends_the_hold() {
        let state = crate::host::commands::tests::state();
        let mut hold = FrameHold::default();
        // Hidden from the start: no input was interpreted yet.
        hold.begin(&state, Some(1.0));
        assert!(!listener_free(&state));
        hold.after_logic(&state, 0.0);
        assert!(listener_free(&state));
        // Shown.
        hold.begin(&state, Some(2.0));
        hold.after_logic(&state, 2.0);
        assert!(!listener_free(&state));
        hold.after_draw(&state, false);
        assert!(listener_free(&state));
        // Hidden again: the input is still the last drawn frame's.
        hold.begin(&state, Some(3.0));
        hold.after_logic(&state, 2.0);
        assert!(listener_free(&state));
        // An input without a time is never the one interpreted.
        hold.begin(&state, None);
        hold.after_logic(&state, 2.0);
        assert!(listener_free(&state));
    }
}
