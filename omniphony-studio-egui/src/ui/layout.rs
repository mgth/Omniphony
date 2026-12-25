//! Side-panel geometry: `src/ui/layout/overlay-layout-state.js` and
//! `src/ui/side-panels.js`. Both overlays can be resized by dragging their
//! inner edge and collapsed to a strip; the widths are clamped so the two can
//! meet in the middle but never overlap, and they persist between sessions.
//! The viewport is drawn behind them at full size, so no panel change can move
//! the scene (the rule `CLAUDE.md` states for the web Studio).

use serde::{Deserialize, Serialize};

pub const MIN_WIDTH: f32 = 220.0;
pub const DEFAULT_WIDTH: f32 = 440.0;
/// `COLLAPSED_WIDTH_REM = 1.8` at a 16 px root.
pub const COLLAPSED_WIDTH: f32 = 28.8;
/// The web panel is content-box: its footprint adds the padding and border.
pub const PANEL_CHROME: f32 = 2.0 * super::theme::PANEL_PADDING_X + 2.0;
const SAFETY_GAP: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PanelState {
    pub width: f32,
    pub collapsed: bool,
}

impl Default for PanelState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            collapsed: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct OverlayLayout {
    pub left: PanelState,
    pub right: PanelState,
}

impl OverlayLayout {
    pub fn side(&self, side: Side) -> &PanelState {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    pub fn side_mut(&mut self, side: Side) -> &mut PanelState {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }

    /// On-screen footprint: a collapsed panel drops its padding and border.
    pub fn effective_width(&self, side: Side) -> f32 {
        let s = self.side(side);
        if s.collapsed {
            COLLAPSED_WIDTH
        } else {
            s.width + PANEL_CHROME
        }
    }

    /// `clampWidth`: at least `MIN_WIDTH`, at most what the other panel and
    /// the outer margins leave.
    pub fn clamp_width(&self, width: f32, side: Side, viewport_width: f32) -> f32 {
        let other = match side {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        };
        let reserve = 2.0 * super::theme::PANEL_EDGE_MARGIN + SAFETY_GAP;
        let max = (viewport_width - self.effective_width(other) - PANEL_CHROME - reserve)
            .floor()
            .max(MIN_WIDTH);
        width.clamp(MIN_WIDTH, max)
    }

    pub fn clamp_all(&mut self, viewport_width: f32) {
        self.left.width = self.clamp_width(self.left.width, Side::Left, viewport_width);
        self.right.width = self.clamp_width(self.right.width, Side::Right, viewport_width);
    }

    pub fn set_width(&mut self, side: Side, width: f32, viewport_width: f32) {
        let clamped = self.clamp_width(width, side, viewport_width);
        self.side_mut(side).width = clamped;
    }

    pub fn toggle_collapsed(&mut self, side: Side, viewport_width: f32) {
        let s = self.side_mut(side);
        s.collapsed = !s.collapsed;
        self.clamp_all(viewport_width);
    }

    /// Open the left panel for this launch only, when `asked` and it is
    /// collapsed. Whether it was: [`OverlayLayout::keep`] then keeps it as
    /// the user left it.
    pub fn lend_left(&mut self, asked: bool) -> bool {
        let lent = asked && self.left.collapsed;
        if lent {
            self.left.collapsed = false;
        }
        lent
    }

    /// Bring the kept layout (`self`, what the preferences hold) up to date
    /// with a frame: `start` is the layout the frame began with, clamped to
    /// the window, and `drawn` what the user made of it.
    ///
    /// The two are the same, unless the left panel is `lent`: open for this
    /// launch while the user keeps it collapsed. Then only what the user did
    /// is kept, a toggle or a new width, and nothing the open panel causes:
    /// neither that it is open, nor the room it takes from the other one.
    /// Collapsing it ends the loan, and gives that room back.
    pub fn keep(
        &mut self,
        lent: &mut bool,
        start: &OverlayLayout,
        drawn: &mut OverlayLayout,
        viewport_width: f32,
    ) {
        if !*lent {
            *self = *drawn;
            return;
        }
        let toggled = [Side::Left, Side::Right]
            .into_iter()
            .any(|side| start.side(side).collapsed != drawn.side(side).collapsed);
        if toggled {
            // The widths a toggle changes, it changes to make room.
            self.right.collapsed = drawn.right.collapsed;
        } else {
            for side in [Side::Left, Side::Right] {
                let width = drawn.side(side).width;
                if width != start.side(side).width {
                    self.side_mut(side).width = width;
                }
            }
        }
        self.clamp_all(viewport_width);
        if drawn.left.collapsed {
            *lent = false;
            *drawn = *self;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_clamp_so_the_panels_cannot_overlap() {
        let mut layout = OverlayLayout::default();
        layout.clamp_all(1400.0);
        assert!(layout.left.width >= MIN_WIDTH);
        // Both footprints plus the margins fit in the window.
        let total = layout.effective_width(Side::Left) + layout.effective_width(Side::Right);
        assert!(total <= 1400.0, "{total} > 1400");
    }

    #[test]
    fn a_narrow_window_falls_back_to_the_minimum() {
        let mut layout = OverlayLayout::default();
        layout.clamp_all(500.0);
        assert_eq!(layout.left.width, MIN_WIDTH);
    }

    #[test]
    fn collapsing_one_side_frees_width_for_the_other() {
        let mut layout = OverlayLayout::default();
        layout.clamp_all(1400.0);
        let before = layout.clamp_width(f32::MAX, Side::Left, 1400.0);
        layout.toggle_collapsed(Side::Right, 1400.0);
        let after = layout.clamp_width(f32::MAX, Side::Left, 1400.0);
        assert!(after > before);
    }

    /// A Studio launched with its left panel lent (or not), frame by frame
    /// as the app runs it.
    struct Launch {
        kept: OverlayLayout,
        drawn: OverlayLayout,
        lent: bool,
        window: f32,
    }

    impl Launch {
        /// The left panel saved collapsed, the right one 500 points wide.
        fn new(asked: bool, window: f32) -> Self {
            let mut kept = OverlayLayout::default();
            kept.left.collapsed = true;
            kept.right.width = 500.0;
            kept.clamp_all(window);
            let mut drawn = kept;
            let lent = drawn.lend_left(asked);
            Self {
                kept,
                drawn,
                lent,
                window,
            }
        }

        fn frame(&mut self, act: impl FnOnce(&mut OverlayLayout, f32)) {
            let mut start = self.drawn;
            start.clamp_all(self.window);
            let mut drawn = start;
            act(&mut drawn, self.window);
            self.kept
                .keep(&mut self.lent, &start, &mut drawn, self.window);
            self.drawn = drawn;
        }

        fn kept(&self) -> (bool, f32, bool, f32) {
            let (left, right) = (self.kept.left, self.kept.right);
            (left.collapsed, left.width, right.collapsed, right.width)
        }
    }

    /// In a window too narrow for both, the left panel opened for this
    /// launch squeezes the right one: neither is kept.
    #[test]
    fn a_lent_panel_is_not_kept_nor_the_room_it_takes() {
        let mut launch = Launch::new(true, 800.0);
        let before = launch.kept();
        launch.frame(|_, _| {});
        launch.frame(|_, _| {});
        assert!(!launch.drawn.left.collapsed, "open for this launch");
        assert!(launch.drawn.right.width < 500.0, "squeezed");
        assert_eq!(launch.kept(), before);
    }

    /// What the user does to the right panel is kept as they did it, and
    /// the left one stays kept collapsed.
    #[test]
    fn the_right_panel_is_kept_beside_a_lent_one() {
        let mut launch = Launch::new(true, 800.0);
        let left = launch.kept.left.width;
        launch.frame(|l, w| l.toggle_collapsed(Side::Right, w));
        assert_eq!(launch.kept(), (true, left, true, 500.0));
        // Opened again, squeezed: its own width is kept.
        launch.frame(|l, w| l.toggle_collapsed(Side::Right, w));
        assert!(launch.drawn.right.width < 500.0, "squeezed");
        assert_eq!(launch.kept(), (true, left, false, 500.0));
        launch.frame(|l, w| l.set_width(Side::Right, 300.0, w));
        assert_eq!(launch.kept(), (true, left, false, 300.0));
    }

    /// Collapsing the lent panel ends the loan and gives the right one its
    /// room back; opened again, it is the user's, and kept open.
    #[test]
    fn the_loan_ends_when_the_user_collapses_the_panel() {
        let mut launch = Launch::new(true, 800.0);
        let before = launch.kept();
        launch.frame(|_, _| {});
        launch.frame(|l, w| l.toggle_collapsed(Side::Left, w));
        assert!(!launch.lent);
        assert_eq!(launch.kept(), before);
        assert_eq!(launch.drawn.right.width, 500.0, "the room is back");
        launch.frame(|_, _| {});
        assert_eq!(launch.kept(), before);
        launch.frame(|l, w| l.toggle_collapsed(Side::Left, w));
        assert!(!launch.kept.left.collapsed, "opened by the user");
    }

    /// The lent panel resized: its width is kept, for when the user opens
    /// it, and it is still kept collapsed.
    #[test]
    fn a_lent_panel_keeps_the_width_the_user_gives_it() {
        let mut launch = Launch::new(true, 1000.0);
        launch.frame(|l, w| l.set_width(Side::Left, 300.0, w));
        assert_eq!(launch.kept(), (true, 300.0, false, 500.0));
        assert!(launch.lent);
    }

    /// Not launched to pair, or the panel open already: nothing is lent, and
    /// what is drawn is what is kept.
    #[test]
    fn without_a_loan_what_is_drawn_is_kept() {
        let mut launch = Launch::new(false, 800.0);
        assert!(!launch.lent && launch.drawn.left.collapsed);
        launch.frame(|l, w| l.toggle_collapsed(Side::Left, w));
        assert!(!launch.kept.left.collapsed);
        assert_eq!(launch.kept.right.width, launch.drawn.right.width);
        assert!(!OverlayLayout::default().lend_left(true));
    }
}
