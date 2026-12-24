//! Room geometry (`#roomGeometryPanelRoot`, `controls/room-geometry.js`): the
//! five metre dimensions, the derived scale, and the front/rear blend.
//!
//! The renderer works in ratios with the half-width as the unit, so width is
//! the reference: everything else is that measurement divided by the scale.

use egui::{RichText, Ui};

use crate::app::StudioSpike;
use crate::host::commands::speakers;
use crate::i18n::t;
use crate::model::app_state::RoomRatio;
use crate::model::binaural::RenderPath;
use crate::ui::section::Section;
use crate::ui::{help, theme, widgets};

/// The dimensions the form edits, in metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomDimensions {
    pub width: f64,
    pub front: f64,
    pub rear: f64,
    pub height: f64,
    pub lower: f64,
    /// Front/rear weighting, 0..1 (the slider shows it as `b/100−b`).
    pub center_blend: f64,
}

impl RoomDimensions {
    /// `computeRoomGeometryFromInputs` in reverse: the renderer's ratios and
    /// scale read back as metres.
    pub fn from_ratio(ratio: &RoomRatio) -> Self {
        let mpu = ratio.scale_m.max(0.01);
        Self {
            width: ratio.width * mpu * 2.0,
            front: ratio.length * mpu,
            rear: ratio.rear * mpu,
            height: ratio.height * mpu,
            lower: ratio.lower * mpu,
            center_blend: ratio.center_blend,
        }
    }

    /// The dimensions of a measured room from its box (`[min, max]` corners
    /// in metres, renderer frame): the listener need not be centred across
    /// it, so the width is the box's own, not twice the ratios' scale —
    /// which is the farther side wall and is shown apart as the m/u.
    pub fn from_box(box_m: [[f64; 3]; 2], center_blend: f64) -> Self {
        let [lo, hi] = box_m;
        Self {
            width: (hi[0] - lo[0]).max(0.0),
            front: hi[1].max(0.0),
            rear: (-lo[1]).max(0.0),
            height: hi[2].max(0.0),
            lower: (-lo[2]).max(0.0),
            center_blend,
        }
    }

    /// Metres per scene unit: the half-width.
    pub fn meters_per_unit(&self) -> f64 {
        (self.width / 2.0).max(0.01)
    }

    /// The ratios the renderer is sent.
    pub fn to_ratio(self) -> RoomRatio {
        let mpu = self.meters_per_unit();
        RoomRatio {
            width: 1.0,
            length: (self.front.max(0.01) / mpu).max(0.01),
            height: (self.height.max(0.01) / mpu).max(0.01),
            rear: (self.rear.max(0.01) / mpu).max(0.01),
            lower: (self.lower.max(0.01) / mpu).max(0.01),
            center_blend: self.center_blend.clamp(0.0, 1.0),
            scale_m: mpu,
            sphere: false,
            direct: false,
        }
    }
}

impl StudioSpike {
    pub(crate) fn room_geometry_section(&mut self, ui: &mut Ui) {
        let (ratio, frozen, measured) = {
            let live = self.host.read();
            // The measured room a BRIR set's loudspeakers stand in, while
            // the headphones render on them: the room in force, not the
            // user's (#803).
            let measured = (live.app.render_path() == RenderPath::MeasuredRoom)
                .then(|| live.app.brir_room())
                .flatten();
            (
                live.app.room_ratio.clone(),
                live.app.render_backend_state.frozen_room_ratio,
                measured,
            )
        };
        let current = RoomDimensions::from_ratio(&ratio);
        // The renderer's value wins whenever it differs from what this panel
        // last sent, so an edit elsewhere is not silently overwritten.
        if self.profile_edits.room != Some(current) && !self.profile_edits.room_editing {
            self.profile_edits.room = Some(current);
        }
        // A measured room shows its own dimensions, read-only, as a backend
        // that freezes the room does; the user's room keeps its edit and
        // comes back with it. Its dimensions are the published box's (the
        // listener may stand off-centre) and its scale the ratios' own.
        let frozen = frozen || measured.is_some();
        let mut edit = match &measured {
            Some(room) => RoomDimensions::from_box(room.box_m, room.ratio.center_blend),
            None => self.profile_edits.room.unwrap_or(current),
        };
        let meters_per_unit = match &measured {
            Some(room) => room.ratio.scale_m.max(0.01),
            None => edit.meters_per_unit(),
        };
        let summary = format!(
            "m/u {:.2} • X {:.2}m • Y {:.2}m • Z {:.2}m",
            meters_per_unit,
            edit.width,
            edit.front + edit.rear,
            edit.height + edit.lower
        );
        // The guides exist to be read while these numbers are being edited,
        // so they follow the panel rather than a switch of their own.
        let open = Section::new("roomGeometrySection", "room.title")
            .icon(&crate::ui::icons::SECTION_ROOM)
            .info("room")
            .summary(summary)
            .show(ui, |ui| {
                if let Some(room) = &measured {
                    widgets::note(
                        ui,
                        t(if room.estimated {
                            "room.measuredEstimated"
                        } else {
                            "room.measuredFile"
                        }),
                    );
                }
                ui.add_enabled_ui(!frozen, |ui| {
                    let mut step = Step::default();
                    // `#roomGeometryForm`: three columns, one per axis — the
                    // width and the scale it sets under X, the two depths
                    // under Y, the two heights under Z.
                    ui.columns(3, |columns| {
                        axis_header(&mut columns[0], "X");
                        axis_header(&mut columns[1], "Y");
                        axis_header(&mut columns[2], "Z");
                        step |= metre_field(
                            &mut columns[0],
                            t("room.axis.width"),
                            "help.room.width",
                            &mut edit.width,
                        );
                        field_label(&mut columns[0], "m/u", None);
                        columns[0].with_layout(
                            egui::Layout::right_to_left(egui::Align::Min),
                            |ui| {
                                ui.label(
                                    RichText::new(format!("{meters_per_unit:.2}"))
                                        .size(11.0)
                                        .color(theme::TEXT),
                                );
                            },
                        );
                        step |= metre_field(
                            &mut columns[1],
                            t("room.axis.length"),
                            "help.room.front",
                            &mut edit.front,
                        );
                        step |= metre_field(
                            &mut columns[1],
                            t("room.axis.rear"),
                            "help.room.rear",
                            &mut edit.rear,
                        );
                        step |= metre_field(
                            &mut columns[2],
                            t("room.axis.height"),
                            "help.room.height",
                            &mut edit.height,
                        );
                        step |= metre_field(
                            &mut columns[2],
                            t("room.axis.lower"),
                            "help.room.lower",
                            &mut edit.lower,
                        );
                    });
                    // The fields' help opens under the whole grid, as the
                    // web anchors it to the form: a column is too narrow for
                    // a paragraph.
                    for key in [
                        "help.room.width",
                        "help.room.front",
                        "help.room.rear",
                        "help.room.height",
                        "help.room.lower",
                    ] {
                        help::card(ui, key);
                    }

                    // The blend only means something with different front and
                    // rear depths.
                    if (edit.front - edit.rear).abs() >= 1e-6 {
                        step |= center_blend_row(ui, &mut edit.center_blend);
                    }

                    if measured.is_some() {
                        // Nothing to keep or send: the fields are disabled
                        // and show the set's room, not the user's.
                        return;
                    }
                    self.profile_edits.room = Some(edit);
                    if step.commit {
                        self.apply_room_geometry(edit);
                    } else if step.preview {
                        // Mid-drag: the scene follows, the renderer waits for
                        // the release, as the web previews while typing and
                        // commits on Enter or blur. Sent every frame, a drag
                        // re-planned the layout at the frame rate.
                        self.profile_edits.room_editing = true;
                        speakers::preview_room_geometry(&self.host, edit.to_ratio());
                    }
                });
            })
            .is_some();
        self.settings.room_guides_visible = open;
    }

    /// Commit the form: the core sends the five messages of
    /// `applyRoomGeometryNow`, in its order, and applies the ratio.
    fn apply_room_geometry(&mut self, edit: RoomDimensions) {
        self.profile_edits.commit(&self.host, || {
            speakers::control_room_geometry(&self.host, edit.to_ratio())
        });
        self.profile_edits.room_editing = false;
    }
}

/// What a control did this frame: moved mid-drag (the scene previews it),
/// or settled (the renderer is sent it).
#[derive(Clone, Copy, Default)]
struct Step {
    preview: bool,
    commit: bool,
}

impl std::ops::BitOrAssign for Step {
    fn bitor_assign(&mut self, other: Self) {
        self.preview |= other.preview;
        self.commit |= other.commit;
    }
}

impl Step {
    /// A drag commits when it is let go; any other change — a typed value on
    /// Enter, an arrow key — commits at once.
    fn of(response: &egui::Response) -> Self {
        let changed = response.changed();
        Self {
            preview: changed,
            commit: response.drag_stopped() || (changed && !response.dragged()),
        }
    }
}

/// An axis letter heading its column.
fn axis_header(ui: &mut Ui, axis: &str) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        ui.label(
            RichText::new(axis)
                .size(theme::FONT_SIZE)
                .color(theme::TEXT_STRONG),
        );
    });
}

/// A field's name, small and right-aligned over it; its help, when it has
/// one, opens from it.
fn field_label(ui: &mut Ui, label: &str, help: Option<&str>) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        let text = RichText::new(label)
            .size(theme::FONT_SIZE_SMALL)
            .color(theme::TEXT_DIM);
        match help {
            Some(key) => {
                help::label(ui, text, key);
            }
            None => {
                ui.label(text);
            }
        }
    });
}

/// One metre field in its column: its name over it, two decimals, never
/// below a centimetre, as wide as the column.
fn metre_field(ui: &mut Ui, label: &str, help: &str, value: &mut f64) -> Step {
    field_label(ui, label, Some(help));
    let mut metres = *value as f32;
    let response = ui.add_sized(
        egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
        egui::DragValue::new(&mut metres)
            .speed(0.01)
            .range(0.01..=f32::MAX)
            .fixed_decimals(2)
            .suffix(" m"),
    );
    let step = Step::of(&response);
    if step.preview {
        *value = f64::from(metres).max(0.01);
    }
    step
}

/// `#roomCenterBlendRow`: the name, the slider taking the room between, and
/// the split as `front/rear`. A double click on either puts it back to
/// 50/50, as the web's `dblclick` on both does.
fn center_blend_row(ui: &mut Ui, blend: &mut f64) -> Step {
    let mut percent = (*blend * 100.0) as f32;
    let (slider, value) =
        widgets::label_row_help(ui, t("room.centerBlend"), "help.room.centerBlend", |ui| {
            let value = ui
                .add(
                    egui::Label::new(
                        RichText::new(format!("{:.0}/{:.0}", percent, 100.0 - percent))
                            .size(11.0)
                            .color(theme::TEXT),
                    )
                    .sense(egui::Sense::click())
                    .selectable(false),
                )
                .on_hover_text(t("room.centerBlend.resetTitle"));
            let slider = ui.add(
                widgets::stepped(egui::Slider::new(&mut percent, 0.0..=100.0), 1.0)
                    .show_value(false),
            );
            (slider, value)
        });
    if slider.double_clicked() || value.double_clicked() {
        *blend = 0.5;
        return Step {
            preview: true,
            commit: true,
        };
    }
    let step = Step::of(&slider);
    if step.preview {
        *blend = f64::from(percent / 100.0);
    }
    step
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A measured room's dimensions come from its box: a listener 2 m from
    /// one side wall and 3 m from the other stands in a 5 m wide room, not
    /// the 6 m that twice the ratios' scale (the farther wall) would say.
    #[test]
    fn a_measured_rooms_dimensions_are_its_box() {
        let dims = RoomDimensions::from_box([[-2.0, -1.0, -1.2], [3.0, 4.5, 1.8]], 0.25);
        assert_eq!(
            dims,
            RoomDimensions {
                width: 5.0,
                front: 4.5,
                rear: 1.0,
                height: 1.8,
                lower: 1.2,
                center_blend: 0.25,
            }
        );
        // What the ratios reconstruct, off-centre: the farther wall twice.
        let ratio = RoomRatio {
            width: 1.0,
            length: 1.5,
            height: 0.6,
            rear: 1.0 / 3.0,
            lower: 0.4,
            center_blend: 0.25,
            scale_m: 3.0,
            sphere: false,
            direct: false,
        };
        assert_eq!(RoomDimensions::from_ratio(&ratio).width, 6.0);
    }

    /// The renderer keeps the blend as an `f32` and echoes it back, so the
    /// `59 %` the slider sent returns as `58.999996 %`. A stepped slider that
    /// snapped an existing value to its grid while drawing reported a change
    /// nobody made: the form committed on every frame, the renderer re-planned
    /// the layout at the frame rate and echoed the same value again — a loop
    /// that only stopped with the section folded.
    #[test]
    fn an_echoed_blend_is_not_a_change() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(360.0, 60.0));
        let echoed = f64::from(0.59_f32);
        let mut blend = echoed;
        for frame in 0..3 {
            let mut step = Step::default();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| step = center_blend_row(ui, &mut blend),
            );
            // Nothing paints here; egui still wants its font atlas taken.
            output.textures_delta.clear();
            assert!(
                !step.preview && !step.commit,
                "frame {frame}: the slider reported a change nobody made"
            );
        }
        assert_eq!(blend, echoed, "the slider rewrote a value nobody touched");
    }
}
