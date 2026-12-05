//! `.info-section`: a rule, a header made of a title, an optional widget, an
//! optional one-line summary and a chevron, and a body that expands in place.
//!
//! The body takes its full height. The web bounds an open section
//! (`--panel-open-max-height: min(44vh, 420px)`) and scrolls it inside; here
//! the overlays already have a fixed extent and one scroll each, so a bound
//! per section only nested a second scrollbar inside the first — a list of
//! twenty speakers in a box of its own, inside a panel that scrolls anyway.
//! An expanding section still cannot resize anything outside its overlay:
//! the overlay's own scroll absorbs it.

use egui::Ui;

use super::{icons, theme};

/// The header icon's box. Smaller than the bar's buttons: it sits beside an
/// 11 pt title and must read as part of the line, not as a button on it.
const ICON_SIZE: f32 = 13.0;

/// The header's disclosure triangle, rotated by `openness` (0 = closed).
fn paint_chevron(ui: &Ui, rect: egui::Rect, openness: f32) {
    let colour = theme::TEXT_MUTED;
    let rect = egui::Rect::from_center_size(rect.center(), egui::vec2(7.0, 7.0));
    let angle = openness * std::f32::consts::FRAC_PI_2;
    let (sin, cos) = angle.sin_cos();
    let points: Vec<egui::Pos2> = [
        egui::vec2(-0.5, -1.0),
        egui::vec2(-0.5, 1.0),
        egui::vec2(1.0, 0.0),
    ]
    .into_iter()
    .map(|v| {
        let v = egui::vec2(v.x * cos - v.y * sin, v.x * sin + v.y * cos);
        rect.center() + v * rect.width() * 0.6
    })
    .collect();
    ui.painter().add(egui::Shape::convex_polygon(
        points,
        colour,
        egui::Stroke::NONE,
    ));
}

/// The icon's colour at a given openness: `TEXT_MUTED` folded, the title's
/// `TEXT_STRONG` open, and the animation between the two as the chevron turns.
fn icon_colour(openness: f32) -> egui::Color32 {
    let t = openness.clamp(0.0, 1.0);
    let folded = egui::Rgba::from(theme::TEXT_MUTED);
    let open = egui::Rgba::from(theme::TEXT_STRONG);
    egui::Color32::from(folded * (1.0 - t) + open * t)
}

/// What a section's "i" opens, built only when the glyph is hovered or
/// clicked.
#[derive(Clone, Copy)]
enum Explains<'a> {
    /// A `<prefix>.infoTitle` / `<prefix>.infoBody` pair.
    Info(&'a str),
    /// A `help.*` string under the section's own title.
    Help(&'a str),
}

pub struct Section<'a> {
    id: &'a str,
    title: String,
    /// The glyph before the title, one per section, from [`icons`].
    icon: Option<&'static icons::Icon>,
    summary: Option<String>,
    explains: Option<Explains<'a>>,
    default_open: bool,
    /// A two-state button at the header's right end (`.panel-toggle-btn`),
    /// and what it says on hover. See [`Section::header_toggled`].
    header_toggle: Option<(bool, &'a str)>,
    /// Drawn in the header between the title and the summary, whether the
    /// section is open or closed: a readout worth keeping in view.
    header_widget: Option<Box<dyn FnOnce(&mut Ui) + 'a>>,
    /// Whether the rows (kept and body) take input. The header always does:
    /// opening or folding a section is display state.
    enabled: bool,
}

/// Where the header row's rect of the last frame is kept, so the "i" can be
/// shown for a pointer anywhere on the row.
fn row_id(section: &str) -> egui::Id {
    egui::Id::new(("section-header-row", section))
}

/// Where a header toggle leaves its click for the caller to pick up.
/// Which sections are open, by section id: seeded from the preferences at
/// start-up, updated on every toggle, and read back by the app through
/// [`take_changed_open_states`] — the preferences file, not egui's memory, is
/// what remembers them across launches (docs/persistence-policy.md).
pub type OpenStates = std::collections::BTreeMap<String, bool>;

fn open_states_id() -> egui::Id {
    egui::Id::new("section-open-states")
}

fn open_states_changed_id() -> egui::Id {
    egui::Id::new("section-open-states-changed")
}

/// Hand the saved open sections to the widgets, before the first frame.
pub fn seed_open_states(ctx: &egui::Context, states: OpenStates) {
    ctx.data_mut(|d| d.insert_temp(open_states_id(), states));
}

/// The open sections, when one was toggled since the last call.
pub fn take_changed_open_states(ctx: &egui::Context) -> Option<OpenStates> {
    ctx.data_mut(|d| {
        d.remove_temp::<bool>(open_states_changed_id())?;
        Some(
            d.get_temp_mut_or_default::<OpenStates>(open_states_id())
                .clone(),
        )
    })
}

fn toggle_id(section: &str) -> egui::Id {
    egui::Id::new(("section-header-toggle", section))
}

fn open_request_id(section: &str) -> egui::Id {
    egui::Id::new(("section-open-request", section))
}

/// Ask a section to open on its next frame, from outside its panel (the
/// viewport's badge): the widget takes the request when it draws.
pub fn request_open(ctx: &egui::Context, section_id: &str) {
    ctx.data_mut(|d| d.insert_temp(open_request_id(section_id), true));
    ctx.request_repaint();
}

impl<'a> Section<'a> {
    /// `id` is the DOM id of the web section, so state survives reordering;
    /// `title_key` is its `data-i18n` key.
    pub fn new(id: &'a str, title_key: &str) -> Self {
        Self {
            id,
            title: crate::i18n::t(title_key).to_owned(),
            icon: None,
            summary: None,
            explains: None,
            default_open: false,
            header_toggle: None,
            header_widget: None,
            enabled: true,
        }
    }

    /// The header's glyph, drawn between the chevron and the title: what the
    /// section is about, readable before its title is, and the same whether
    /// the section is open or folded. Muted while folded, the title's colour
    /// once open, as the chevron turns.
    pub fn icon(mut self, icon: &'static icons::Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    /// The collapsed header's one-line summary (`.panel-summary`).
    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// A `help.*` string explaining the whole section, opened in the centred
    /// overlay under the section's own title, from the header's "i".
    pub fn help(mut self, key: &'a str) -> Self {
        self.explains = Some(Explains::Help(key));
        self
    }

    /// The prefix of an `<id>.infoTitle` / `<id>.infoBody` pair, opened from
    /// the header's "i". The web made the title itself the trigger; here the
    /// title opens the section, as a title is expected to, and the "i" beside
    /// it only shows while the pointer is over the header — or always, on a
    /// touch screen, where nothing hovers.
    pub fn info(mut self, key: &'a str) -> Self {
        self.explains = Some(Explains::Info(key));
        self
    }

    /// A header button showing `on` as ▾ (on) or ▸ (off), as the Objects
    /// section's details toggle does. The section stays a pure widget: the
    /// click is read back with [`Section::header_toggled`] after `show`.
    pub fn header_toggle(mut self, on: bool, hover: &'a str) -> Self {
        self.header_toggle = Some((on, hover));
        self
    }

    /// A widget in the header, between the title and the summary, drawn
    /// whether the section is open or closed — as `#drcGaugeRow` sits in its
    /// header, in view while the section is folded.
    pub fn header_widget(mut self, draw: impl FnOnce(&mut Ui) + 'a) -> Self {
        self.header_widget = Some(Box::new(draw));
        self
    }

    /// Whether the header toggle of section `id` was clicked this frame.
    pub fn header_toggled(ui: &Ui, id: &str) -> bool {
        ui.ctx()
            .data_mut(|d| d.remove_temp::<bool>(toggle_id(id)))
            .unwrap_or(false)
    }

    pub fn default_open(mut self, open: bool) -> Self {
        self.default_open = open;
        self
    }

    /// Shown disabled, header aside, while `enabled` is false: for a
    /// section whose controls commit through the drafts' guard, which
    /// refuses them while the renderer is busy (`StudioSpike::commits_settled`),
    /// so a menu or a slider is greyed out rather than refused once moved.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn show<R>(self, ui: &mut Ui, body: impl FnOnce(&mut Ui) -> R) -> Option<R> {
        self.show_keeping(ui, &mut (), |_, _| {}, |_, ui| body(ui))
    }

    /// [`Section::show`] with rows that stay in view while the section is
    /// folded: `kept` draws under the header whether the body is open or
    /// not, and the body follows it. For the one choice a section hangs on
    /// and that is made more often than the section is opened (the output
    /// mode) — not a way to keep a section's favourite rows out.
    ///
    /// Both closures get `owner`, since each needs the panel's state and two
    /// closures cannot both borrow it.
    pub fn show_keeping<S, R>(
        self,
        ui: &mut Ui,
        owner: &mut S,
        kept: impl FnOnce(&mut S, &mut Ui),
        body: impl FnOnce(&mut S, &mut Ui) -> R,
    ) -> Option<R> {
        let Section {
            id: section_id,
            title,
            icon,
            summary,
            explains,
            default_open,
            header_toggle,
            header_widget,
            enabled,
        } = self;
        let id = ui.make_persistent_id(("section", section_id));
        // The saved state only matters on the first frame: after it egui's
        // own state (and its animation) carries the section.
        let saved = ui.ctx().data_mut(|d| {
            d.get_temp_mut_or_default::<OpenStates>(open_states_id())
                .get(section_id)
                .copied()
        });
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
            ui.ctx(),
            id,
            saved.unwrap_or(default_open),
        );
        if ui
            .ctx()
            .data_mut(|d| d.remove_temp::<bool>(open_request_id(section_id)))
            .is_some()
        {
            state.set_open(true);
        }
        ui.add_space(theme::PANEL_GAP);
        ui.separator();
        // The whole row senses the click, beneath its children, as a list
        // row does: the "i", the header toggle and whatever a header widget
        // holds take their own clicks, and the row gets the rest — the
        // spaces between the chevron, the icon and the title included, which
        // were dead spots in what reads as one clickable line. Full width,
        // so the space after a short title counts too.
        let header = ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(("section-header", section_id))
                .sense(egui::Sense::click()),
            |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let openness = state.openness(ui.ctx());
                    let (rect, chevron) =
                        ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::click());
                    paint_chevron(ui, rect, openness);
                    let icon_response = icon.map(|icon| {
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(ICON_SIZE, ICON_SIZE),
                            egui::Sense::click(),
                        );
                        icons::paint(ui.painter(), rect, icon, icon_colour(openness));
                        response
                    });
                    let text = egui::RichText::new(&title)
                        .size(theme::FONT_SIZE_SECTION)
                        .color(theme::TEXT_STRONG);
                    let title_response = ui.add(
                        egui::Label::new(text)
                            .sense(egui::Sense::click())
                            .selectable(false),
                    );
                    if let Some(explains) = explains {
                        // The "i" beside the title: shown while the header is under
                        // the pointer (last frame's row, so the whole row counts, not
                        // just the title), always on a touch screen. Faded in, and
                        // its space always taken.
                        let row = ui
                            .ctx()
                            .data(|d| d.get_temp::<egui::Rect>(row_id(section_id)));
                        let (hovered_row, touch) = ui.ctx().input(|i| {
                            let over = i
                                .pointer
                                .latest_pos()
                                .is_some_and(|p| row.is_some_and(|r| r.contains(p)));
                            (over, i.has_touch_screen())
                        });
                        let visibility = ui.ctx().animate_bool_with_time(
                            id.with("info-glyph"),
                            hovered_row || touch,
                            0.12,
                        );
                        super::help::info_glyph(ui, visibility, || match explains {
                            Explains::Info(prefix) => super::help::Overlay::info(prefix),
                            Explains::Help(key) => super::help::Overlay::titled(&title, key),
                        });
                    }
                    if let Some(draw) = header_widget {
                        draw(ui);
                    }
                    if summary.is_some() || header_toggle.is_some() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some((on, hover)) = header_toggle {
                                let (rect, response) = ui.allocate_exact_size(
                                    egui::vec2(16.0, 14.0),
                                    egui::Sense::click(),
                                );
                                if response.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        theme::CONTROL_RADIUS,
                                        theme::FILL_HOVER,
                                    );
                                }
                                paint_chevron(ui, rect, if on { 1.0 } else { 0.0 });
                                if response.on_hover_text(hover).clicked() {
                                    ui.ctx()
                                        .data_mut(|d| d.insert_temp(toggle_id(section_id), true));
                                }
                            }
                            let Some(summary) = &summary else {
                                return;
                            };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(summary)
                                        .size(theme::FONT_SIZE_SMALL)
                                        .color(theme::TEXT_MUTED),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        });
                    }
                    // The title opens the section, as a title is expected to, and so
                    // does its icon; the help has its own glyph.
                    let header = chevron.union(title_response);
                    match icon_response {
                        Some(icon) => header.union(icon),
                        None => header,
                    }
                })
                .inner
            },
        );
        ui.ctx()
            .data_mut(|d| d.insert_temp(row_id(section_id), header.response.rect));
        if header.inner.clicked() || header.response.clicked() {
            state.toggle(ui);
            let open = state.is_open();
            ui.ctx().data_mut(|d| {
                d.get_temp_mut_or_default::<OpenStates>(open_states_id())
                    .insert(section_id.to_owned(), open);
                d.insert_temp(open_states_changed_id(), true);
            });
        }
        ui.add_enabled_ui(enabled, |ui| kept(owner, ui));
        state
            .show_body_unindented(ui, |ui| {
                ui.add_enabled_ui(enabled, |ui| body(owner, ui)).inner
            })
            .map(|r| r.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::{Section, icon_colour};
    use crate::ui::{icons, theme};

    /// A section shown disabled still opens and folds from its header
    /// (display state), and its rows take no input.
    #[test]
    fn a_disabled_section_opens_but_its_rows_take_no_input() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0));
        let run = |events: Vec<egui::Event>| {
            let mut seen = (None, None);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    Section::new("disabled", "section.display")
                        .enabled(false)
                        .show_keeping(
                            ui,
                            &mut seen,
                            |seen, ui| seen.0 = Some(ui.is_enabled()),
                            |seen, ui| seen.1 = Some(ui.is_enabled()),
                        );
                },
            );
            output.textures_delta.clear();
            seen
        };
        assert_eq!(
            run(Vec::new()),
            (Some(false), None),
            "folded, kept rows disabled"
        );
        let row = ctx
            .data(|d| d.get_temp::<egui::Rect>(super::row_id("disabled")))
            .expect("the header row of the last frame");
        let title = egui::pos2(row.left() + 40.0, row.center().y);
        let click = |pressed| egui::Event::PointerButton {
            pos: title,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run(vec![
            egui::Event::PointerMoved(title),
            click(true),
            click(false),
        ]);
        for _ in 0..30 {
            run(Vec::new());
        }
        assert_eq!(
            run(Vec::new()),
            (Some(false), Some(false)),
            "opened, body disabled"
        );
    }

    /// The spaces between the chevron, the icon and the title are part of the
    /// click target: a click in the gap after the chevron opens the section.
    /// Before, only the three widgets took clicks, and the gaps between them
    /// were dead spots in what reads as one clickable line.
    #[test]
    fn a_click_between_the_chevron_and_the_icon_opens_the_section() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0));
        let spacing = std::cell::Cell::new(0.0f32);
        let run = |events: Vec<egui::Event>| {
            let mut body_drawn = false;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    spacing.set(ui.spacing().item_spacing.x);
                    Section::new("gaps", "section.display")
                        .icon(&icons::GRID)
                        .show(ui, |_| body_drawn = true);
                },
            );
            output.textures_delta.clear();
            body_drawn
        };
        assert!(!run(Vec::new()), "the section starts folded");
        let row = ctx
            .data(|d| d.get_temp::<egui::Rect>(super::row_id("gaps")))
            .expect("the header row of the last frame");
        // Just past the chevron's 12 pt, halfway through the space before
        // the icon.
        let gap = egui::pos2(row.left() + 12.0 + spacing.get() / 2.0, row.center().y);
        let button = |pressed| egui::Event::PointerButton {
            pos: gap,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run(vec![egui::Event::PointerMoved(gap)]);
        run(vec![button(true)]);
        run(vec![button(false)]);
        assert!(
            run(Vec::new()),
            "a click in the gap after the chevron did not open the section"
        );
    }

    /// A section's icon paints in its header — folded, so it is what tells a
    /// closed section apart — and it takes the header's colours at both ends.
    #[test]
    fn the_icon_paints_in_the_folded_header() {
        let ctx = egui::Context::default();
        let shapes = |with_icon: bool| {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                let section = Section::new("iconed", "section.display").default_open(false);
                let section = if with_icon {
                    section.icon(&icons::GRID)
                } else {
                    section
                };
                section.show(ui, |_| {});
            });
            output.textures_delta.clear();
            output.shapes.len()
        };
        assert!(
            shapes(true) > shapes(false),
            "the icon added nothing to the header"
        );
        assert_eq!(icon_colour(0.0), theme::TEXT_MUTED);
        assert_eq!(icon_colour(1.0), theme::TEXT_STRONG);
    }

    /// The header widget draws while the section is closed; the body does
    /// not. That is what keeps a gauge in view with its section folded.
    #[test]
    fn the_header_widget_shows_while_the_section_is_closed() {
        let ctx = egui::Context::default();
        let (mut widget_drawn, mut body_drawn) = (false, false);
        let mut output = ctx.run_ui(Default::default(), |ui| {
            Section::new("closed", "section.display")
                .default_open(false)
                .header_widget(|_| widget_drawn = true)
                .show(ui, |_| body_drawn = true);
        });
        // Nothing paints here; egui still wants its font atlas taken.
        output.textures_delta.clear();
        assert!(widget_drawn, "the header widget did not draw");
        assert!(!body_drawn, "the body drew while closed");
    }

    /// The kept rows draw under the header of a closed section, and before
    /// the body of an open one.
    #[test]
    fn the_kept_rows_show_while_the_section_is_closed() {
        for open in [false, true] {
            let ctx = egui::Context::default();
            let mut drawn: Vec<&str> = Vec::new();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                Section::new(
                    if open { "kept-open" } else { "kept-closed" },
                    "section.display",
                )
                .default_open(open)
                .show_keeping(
                    ui,
                    &mut drawn,
                    |drawn, _| drawn.push("kept"),
                    |drawn, _| drawn.push("body"),
                );
            });
            output.textures_delta.clear();
            let expected: &[&str] = if open { &["kept", "body"] } else { &["kept"] };
            assert_eq!(drawn, expected);
        }
    }
}

/// The header of an editor pinned at the foot of an overlay
/// (`#speakerEditSection`, `#channelEditSection`): a section's rule and title,
/// without the chevron — a pinned editor does not fold, it closes with its
/// selection — and, at the right end, `trailing` in `TEXT_MUTED`: which of
/// the list's rows the editor is on.
pub fn pinned_header(ui: &mut Ui, title: &str, trailing: Option<&str>) {
    ui.add_space(theme::PANEL_GAP);
    ui.separator();
    ui.horizontal(|ui| {
        ui.add(
            egui::Label::new(
                egui::RichText::new(title)
                    .size(theme::FONT_SIZE_SECTION)
                    .color(theme::TEXT_STRONG),
            )
            .selectable(false),
        );
        if let Some(text) = trailing {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text)
                            .size(theme::FONT_SIZE_SMALL)
                            .color(theme::TEXT_MUTED),
                    )
                    .truncate()
                    .selectable(false),
                );
            });
        }
    });
}
