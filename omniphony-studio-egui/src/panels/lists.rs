//! The object and speaker lists of the right overlay (`#objectsList`,
//! `#speakersList`, `speakers.js`): one `.info-item` per entry with its name
//! chip, level meter with peak-hold cursor, dB readout and the M/S pair.

use egui::{Color32, RichText, Sense, Ui, vec2};

use crate::app::StudioSpike;
use crate::host::commands::gain;
use crate::host::peak_hold::METER_DB_MIN;
use crate::i18n::t;
use crate::model::app_state::Meter;
use crate::model::binaural::RenderPath;
use crate::panels::audio::meter_fraction;
use crate::panels::row_glyphs;
use crate::ui::{section::Section, theme, widgets};
use crate::view::{self, Selection};

use crate::panels::object_test::OBJECT_TEST_SOURCE_ID;

/// The "mute static objects" tool's setting: how long an object still counts
/// as moving after its last move. A test-tool setting
/// (`docs/persistence-policy.md`): kept the moment it changes, sent to the
/// renderer with the switch.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct StaticObjectsPrefs {
    pub hold_ms: f32,
}

impl Default for StaticObjectsPrefs {
    fn default() -> Self {
        Self {
            hold_ms: gain::STATIC_HOLD_MS_DEFAULT,
        }
    }
}

/// The hold the slider shows: while the switch is on, the renderer's, which
/// is what is heard (another client may have set it); while off, the one
/// this Studio turns it on with.
fn shown_hold(on: bool, live_ms: f32, pref_ms: f32) -> f32 {
    if on { live_ms } else { pref_ms }
}

/// The hold as read on its slider: whole milliseconds below a second.
fn format_hold(ms: f32) -> String {
    if ms < 999.5 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

/// One row of a list, already read out of the model.
struct Row {
    id: String,
    label: String,
    meter: Option<Meter>,
    hold: Option<f64>,
    muted: bool,
    /// Left out of the render by something other than its M (the source box,
    /// or "mute static objects"): silent like a mute while its M is off, and
    /// drawn faded as a muted row is. The key of the note saying why.
    excluded: Option<&'static str>,
    /// The one entry left playing while every other is muted: its S is lit.
    soloed: bool,
    colour: Color32,
    /// Extra note shown after the label (bed channels, gain).
    detail: Option<String>,
    /// The detail is a gain that acts on nothing right now (a measurement
    /// companion's noise skips it): struck through, the hover says why.
    detail_struck: bool,
    /// The name of the stream's tag on this channel (`Dialogue`), on a line
    /// of its own above the meter line.
    tag: Option<String>,
    /// Normalised position, for the plan thumbnail.
    position: Option<[f64; 3]>,
    /// False for a direct feed, which sits outside the room model.
    spatialize: bool,
    /// Band limits, for the crossover glyph. Only a speaker has one: an
    /// object is not filtered, and a "full band" glyph on every object row
    /// would be a column of noise.
    speaker: bool,
    freq_low: Option<f32>,
    freq_high: Option<f32>,
    /// A read-only speaker (a BRIR set's own loudspeaker): no mute, no solo,
    /// no reordering — it can only be selected.
    fixed: bool,
    /// A speaker of a headphone room, virtual or measured: its thumbnail's
    /// frame is dashed, as the scene draws its cube in wire.
    virtual_speaker: bool,
    /// How much of the selected object this entry carries, 0..1, and the same
    /// split per crossover band. Both empty unless an object is selected.
    contribution: Option<f64>,
    band_gains: Vec<f64>,
    /// The object's extents, `[w, d, h]` in 0..1 — only objects have them.
    size: Option<[f32; 3]>,
    /// Trail points are still alive for this object, i.e. it is moving.
    moving: bool,
    /// What the vertical badge carries: a short code, or an icon for a
    /// synthesized object (whose full name then shows on hover).
    strip: String,
    strip_icon: Option<row_glyphs::BadgeIcon>,
    /// The badge carries the object's own colour, as `.object-colorized` does
    /// when the colour switch is on.
    colorized: bool,
    /// The object's coordinate line (`.object-head`), when details are on.
    details: Option<RowDetails>,
}

/// `.object-head`: where the object is, in both coordinate systems, and the
/// speaker it lands on most — or the one it is routed to.
struct RowDetails {
    coords: String,
    /// `.object-topright`.
    target: String,
    /// Says what `target` is when it is a routing rather than a gain.
    target_hover: Option<String>,
}

impl StudioSpike {
    pub(crate) fn objects_section(&mut self, ui: &mut Ui) {
        let rows = self.object_rows();
        let cutoffs = self.crossover_cutoffs();
        Section::new("objectsSection", "section.objects")
            .icon(&crate::ui::icons::OBJECTS)
            .default_open(true)
            .summary(format!("{}", rows.len()))
            .header_toggle(
                self.settings.show_object_details,
                t("display.showObjectDetails"),
            )
            .show(ui, |ui| {
                self.metering_row(ui);
                // Injecting a test object is a tool, not listening; muting the
                // static objects is one too, for listening to what moves.
                if self.advanced {
                    self.object_test_feature_row(ui);
                    self.mute_static_objects_rows(ui);
                }
                if rows.is_empty() {
                    widgets::note(ui, t("objects.none"));
                }
                for row in &rows {
                    let selected = self.selection.object.as_deref() == Some(row.id.as_str());
                    let (action, rect) = list_row(
                        ui,
                        "objects",
                        row,
                        RowState {
                            selected,
                            dragging: false,
                            flash: false,
                        },
                        &cutoffs,
                    );
                    if selected {
                        self.reveal_selected_row(ui, rect);
                    }
                    self.apply_row_action(action, row, false);
                }
            });
        if Section::header_toggled(ui, "objectsSection") {
            self.settings.show_object_details = !self.settings.show_object_details;
        }
    }

    /// "Mute static objects": the renderer silences everything that is not
    /// moving, the bed included, so only moving objects are heard. The switch
    /// is the renderer's (echoed on `/state/mute_static_objects`), transient
    /// like a mute. While it is on, the slider shows the hold the renderer
    /// holds, whoever set it; while off, the hold this Studio turns it on
    /// with, a test-tool setting kept in the prefs. Both rows are always
    /// there, so nothing above the list moves; an engine that predates the
    /// control greys them out.
    fn mute_static_objects_rows(&mut self, ui: &mut Ui) {
        let (mut on, live_hold, supported) = {
            let host = self.host.read();
            (
                host.app.mute_static_objects,
                host.app.static_objects_hold_ms,
                host.app.supports_mute_static_objects(),
            )
        };
        let pref_hold = self.prefs.static_objects.hold_ms;
        ui.add_enabled_ui(supported, |ui| {
            widgets::label_row_help(
                ui,
                t("objects.muteStatic"),
                "help.muteStaticObjects",
                |ui| {
                    if widgets::switch(ui, &mut on, t("objects.muteStatic")).changed() {
                        // Turned on with this Studio's hold; turned off, the
                        // renderer's is left as it is.
                        gain::control_mute_static_objects(&self.host, on, on.then_some(pref_hold));
                    }
                },
            );
            let mut hold = shown_hold(on, live_hold, pref_hold);
            if widgets::log_slider_help(
                ui,
                &t("objects.staticHold"),
                "help.staticObjectsHold",
                &mut hold,
                gain::STATIC_HOLD_MS_MIN..=gain::STATIC_HOLD_MS_MAX,
                1.0,
                format_hold,
            ) {
                self.prefs.static_objects.hold_ms = hold;
                self.mark_prefs_dirty();
                if on {
                    gain::control_mute_static_objects(&self.host, true, Some(hold));
                }
            }
        });
    }

    /// The two ear rows (`#hpChannelsList`). They are the output in binaural
    /// mode, so they carry the same meter and mute a speaker row does — but
    /// they are addressed by ear, not by layout index.
    pub(crate) fn headphones_section(&mut self, ui: &mut Ui) {
        if !self.host.read().app.render_path().is_binaural() {
            return;
        }
        // A mute pattern that no longer matches the solo interpretation
        // drops it, as the web does.
        if let Some(solo) = self.ear_solo {
            let muted = self.ear_muted();
            if muted[solo] || !muted[1 - solo] {
                self.ear_solo = None;
            }
        }
        let rows = self.ear_rows();
        ui.add_space(theme::PANEL_GAP);
        ui.separator();
        // The output mode's own word: the web hard-codes "Headphones" here.
        ui.label(
            RichText::new(t("outputMode.headphones"))
                .size(theme::FONT_SIZE_SECTION)
                .color(theme::TEXT_STRONG),
        );
        for (ear, row) in rows.iter().enumerate() {
            let (action, _) = list_row(ui, "ears", row, RowState::default(), &[]);
            match action {
                RowAction::Mute => self.toggle_ear_mute(ear, !row.muted),
                RowAction::Solo => self.toggle_ear_solo(ear),
                _ => {}
            }
        }
    }

    /// The two ears' mutes, from the engine's `ears` state.
    fn ear_muted(&self) -> [bool; 2] {
        let live = self.host.read();
        let muted = |ear: usize| {
            live.app
                .binaural
                .as_ref()
                .and_then(|b| b.get("ears"))
                .and_then(|e| e.get(ear))
                .and_then(|e| e.get("muted"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        };
        [muted(0), muted(1)]
    }

    fn ear_rows(&self) -> Vec<Row> {
        let muted = self.ear_muted();
        let live = self.host.read();
        ["L", "R"]
            .into_iter()
            .enumerate()
            .map(|(ear, label)| {
                let key = ear.to_string();
                Row {
                    id: key.clone(),
                    label: label.to_owned(),
                    strip: label.to_owned(),
                    strip_icon: None,
                    meter: live.ear_levels.get(&key).cloned(),
                    hold: live.peak_hold(&format!("ear:{key}")),
                    muted: muted[ear],
                    excluded: None,
                    soloed: self.ear_solo == Some(ear),
                    colour: theme::TEXT,
                    detail: None,
                    detail_struck: false,
                    tag: None,
                    position: None,
                    spatialize: true,
                    speaker: false,
                    freq_low: None,
                    freq_high: None,
                    fixed: false,
                    virtual_speaker: false,
                    contribution: None,
                    band_gains: Vec::new(),
                    size: None,
                    moving: false,
                    colorized: false,
                    details: None,
                }
            })
            .collect()
    }

    /// `control_ear_mute`: the ear is the argument, not an index into a layout.
    fn set_ear_muted(&mut self, ear: usize, muted: bool) {
        crate::host::commands::binaural::control_ear_mute(&self.host, ear as u32, muted);
    }

    /// `toggleEarMute`: a manual mute drops the solo interpretation; the
    /// buttons then just mirror the two raw mutes.
    fn toggle_ear_mute(&mut self, ear: usize, muted: bool) {
        self.ear_solo = None;
        self.set_ear_muted(ear, muted);
    }

    /// `toggleEarSolo`: the other ear is muted and this one is not; pressed
    /// again, the other ear comes back. Which of the two was pressed is
    /// remembered here, as the web does: the two raw mutes alone cannot
    /// tell a solo from a manual mute of the other ear.
    fn toggle_ear_solo(&mut self, ear: usize) {
        let other = 1 - ear;
        if self.ear_solo == Some(ear) {
            self.ear_solo = None;
            self.set_ear_muted(other, false);
        } else {
            self.ear_solo = Some(ear);
            self.set_ear_muted(ear, false);
            self.set_ear_muted(other, true);
        }
    }

    pub(crate) fn speakers_section(&mut self, ui: &mut Ui) {
        // On the direct headphone path nothing feeds the speakers, so the
        // list stands down; the two rooms render through them into the ears.
        let path = self.host.read().app.render_path();
        if path == RenderPath::Direct {
            return;
        }
        let rows = self.speaker_rows();
        let cutoffs = self.crossover_cutoffs();
        // A clip lights the speaker's own chip for a second, restarting rather
        // than stacking when clips repeat.
        let clip = {
            let live = self.host.read();
            live.clip
                .filter(|(_, at)| at.elapsed() < CLIP_FLASH)
                .map(|(index, _)| index)
        };
        let (layout_name, brir) = {
            let live = self.host.read();
            let brir = live.app.brir_speakers.is_some();
            let name = if brir {
                t("speakers.brirLayout").to_string()
            } else {
                let name = live
                    .app
                    .layouts
                    .iter()
                    .find(|l| Some(&l.key) == live.app.selected_layout_key.as_ref())
                    .map(|l| l.name.clone())
                    .unwrap_or_default();
                // The layout stands in for a room on headphones: the summary
                // says so, as the scene draws its speakers in wire.
                if path == RenderPath::VirtualRoom {
                    format!("{} · {name}", t("speakers.kind.virtual"))
                } else {
                    name
                }
            };
            (name, brir)
        };
        Section::new("speakersSection", "section.speakers")
            .icon(&crate::ui::icons::SECTION_SPEAKERS)
            .default_open(true)
            .summary(layout_name)
            .show(ui, |ui| {
                if brir {
                    // The set's own loudspeakers stand in for the layout:
                    // nothing to load, edit or trim, and the layout itself is
                    // kept for the speakers.
                    widgets::note(ui, t("speakers.brirReadOnly"));
                } else {
                    self.layout_actions(ui);
                }
                if rows.is_empty() {
                    widgets::note(ui, t("speakers.none"));
                }
                self.speaker_list(ui, &rows, &cutoffs, clip);
            });
    }

    /// The speaker rows, in the order they are shown.
    ///
    /// Reordering follows the pointer, as the web's list does: the row picked
    /// up by its badge moves through the list while it is dragged, the others
    /// making room, so where it will land is where it is. Near the list's top
    /// or bottom edge the list scrolls to reach further; Escape puts it back.
    /// The drop is sent to the renderer, and the new order stays on screen
    /// until the layout comes back in it.
    fn speaker_list(&mut self, ui: &mut Ui, rows: &[Row], cutoffs: &[f64], clip: Option<i32>) {
        let pointer = ui.ctx().pointer_interact_pos();
        if self.speaker_drag.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.speaker_drag = None;
        }
        let from = self.speaker_drag;

        // A drop still in flight: done once the moved row is where it was
        // dropped, or given up after a second.
        if let Some(pending) = &self.speaker_move_pending
            && (pending.at.elapsed() > PENDING_MOVE_TIMEOUT
                || rows
                    .get(pending.to)
                    .is_some_and(|row| row.label == pending.label))
        {
            self.speaker_move_pending = None;
        }

        let mut order: Vec<usize> = (0..rows.len()).collect();
        let mut target = None;
        if let Some(from) = from.filter(|f| *f < rows.len()) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            if let Some(p) = pointer {
                let slot = drop_slot(&self.speaker_row_rects, from, p.y);
                order = reordered(rows.len(), from, slot);
                target = Some(slot);
                autoscroll(ui, p.y);
            }
        } else if let Some(pending) = &self.speaker_move_pending {
            order = reordered(rows.len(), pending.from, pending.to);
        }
        // The selection already names the moved speaker by its new index
        // while the rows still carry the old ones.
        let in_flight = from.is_none() && self.speaker_move_pending.is_some();

        // Rows slide to where they are laid out rather than jumping there.
        // Each keeps its drawn position, relative to the list's top so that
        // scrolling does not count as motion, under a key that follows the
        // speaker rather than its index: the index changes when the renderer
        // echoes a move, and the row should not slide for that.
        let ctx = ui.ctx().clone();
        let list_top = ui.cursor().top();
        let keys = row_keys(rows);
        let mut rects = Vec::with_capacity(rows.len());
        let mut lifted: Option<(usize, egui::Rect, bool, bool)> = None;
        for (shown_at, &position) in order.iter().enumerate() {
            let row = &rows[position];
            let index: Option<usize> = row.id.parse().ok();
            let selected = if in_flight {
                self.selection.speaker == Some(shown_at)
            } else {
                index.is_some() && self.selection.speaker == index
            };
            let flash = index.is_some_and(|i| clip == Some(i as i32));
            if from.is_some() && from == index {
                // The dragged row leaves an empty slot where it will land; it
                // is drawn after the others, over them, following the pointer.
                let height = self
                    .speaker_row_rects
                    .iter()
                    .find(|(i, _)| *i == position)
                    .map_or(40.0, |(_, r)| r.height());
                let (slot, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
                rects.push((position, slot));
                lifted = Some((position, slot, selected, flash));
                continue;
            }
            let laid_at = ui.cursor().top() - list_top;
            let shown = ctx.animate_value_with_time(keys[position], laid_at, ROW_SLIDE);
            let (action, rect) = ui
                .with_visual_transform(
                    egui::emath::TSTransform::from_translation(vec2(0.0, shown - laid_at)),
                    |ui| {
                        list_row(
                            ui,
                            "speakers",
                            row,
                            RowState {
                                selected,
                                dragging: false,
                                flash,
                            },
                            cutoffs,
                        )
                    },
                )
                .inner;
            rects.push((position, rect));
            if matches!(action, RowAction::DragStart) {
                self.speaker_drag = index;
                self.speaker_drag_grab = pointer.map_or(0.0, |p| p.y - rect.top());
            }
            if selected && from.is_none() {
                self.reveal_selected_row(ui, rect);
            }
            self.apply_row_action(action, row, true);
        }

        if let Some((position, slot, selected, flash)) = lifted {
            // Under the pointer, held where it was taken, and kept within the
            // list so it cannot be carried off over the scene.
            let bottom = rects
                .iter()
                .map(|(_, r)| r.bottom())
                .fold(slot.bottom(), f32::max);
            let top = pointer
                .map_or(slot.top(), |p| p.y - self.speaker_drag_grab)
                .clamp(list_top, (bottom - slot.height()).max(list_top));
            // Seeded where it is drawn, so that on release it slides from
            // there into its slot.
            ctx.animate_value_with_time(keys[position], top - list_top, 0.0);
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(slot)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            child.with_visual_transform(
                egui::emath::TSTransform::from_translation(vec2(0.0, top - slot.top())),
                |ui| {
                    ui.painter().add(
                        egui::Shadow {
                            offset: [0, 4],
                            blur: 14,
                            spread: 0,
                            color: Color32::from_black_alpha(140),
                        }
                        .as_shape(slot, egui::CornerRadius::same(theme::CONTROL_RADIUS)),
                    );
                    list_row(
                        ui,
                        "speakers",
                        &rows[position],
                        RowState {
                            selected,
                            dragging: true,
                            flash,
                        },
                        cutoffs,
                    );
                },
            );
        }
        self.speaker_row_rects = rects;

        if let (Some(from), Some(to)) = (from, target)
            && ui.input(|i| i.pointer.any_released())
        {
            self.speaker_drag = None;
            if from != to {
                self.speaker_move_pending = Some(PendingMove {
                    from,
                    to,
                    label: rows[from].label.clone(),
                    at: std::time::Instant::now(),
                });
                self.move_speaker(from, to);
            }
        } else if from.is_some() && ui.input(|i| i.pointer.any_released()) {
            self.speaker_drag = None;
        }
    }

    /// The band edges the layout's spatialized speakers imply. Derived, never
    /// stored: a stored copy goes stale the moment a band limit is edited.
    fn crossover_cutoffs(&self) -> Vec<f64> {
        let live = self.host.read();
        crate::model::layouts::crossover_cutoffs(&live.selected_speakers())
    }

    fn object_rows(&self) -> Vec<Row> {
        let live = self.host.read();
        // Trail points are filtered by age at draw time rather than pruned from
        // the store, so "is it moving" has to apply the same time-to-live —
        // otherwise a badge stays lit forever once its object has moved once.
        let now = std::time::Instant::now();
        let ttl = self.settings.trails.ttl;
        let speakers = live.selected_speakers();
        // The mirror of the speaker list's overlay: with a speaker selected,
        // each object row says what that object puts through it.
        let selected_speaker = self.selection.speaker;
        let show_details = self.settings.show_object_details;
        // While the renderer reads positions on the sphere, the polar
        // readout is where the object is heard, as the scene draws it.
        let sphere = live.app.reads_on_sphere().then(|| live.app.display_room());
        // One band's gains, or the full band's while every band is shown.
        let band = (!self.volume_settings.all_bands).then_some(self.settings.heatmap_band_index);
        let mut rows: Vec<Row> = live
            .app
            .sources
            .iter()
            .map(|(id, src)| {
                // The stored tag, as the scene reads it: a name is not a tag,
                // and one starting with an A or a B is not a semantic colour.
                let (base, semantic) = view::objects::base_color(id, src.source_tag.as_deref());
                let name = view::objects::display_name(id, src.name.as_deref());
                let (strip_icon, strip) = object_badge(id, &name, src.kind.as_deref());
                let direct = direct_speaker(src.fixed, src.direct_speaker_index, speakers.len())
                    .and_then(|index| speakers.get(index));
                Row {
                    id: id.clone(),
                    label: name,
                    strip,
                    strip_icon,
                    meter: live.app.source_levels.get(id).cloned(),
                    hold: live.peak_hold(&format!("src:{id}")),
                    muted: live.app.object_mutes.get(id).is_some_and(|m| *m != 0),
                    excluded: if live.outside_source_bounds(src) {
                        Some("sourceBounds.rowExcluded")
                    } else if live.muted_as_static(src) {
                        Some("objects.rowStaticMuted")
                    } else {
                        None
                    },
                    soloed: false,
                    colour: Color32::from_rgb(
                        (base[0].powf(1.0 / 2.2) * 255.0) as u8,
                        (base[1].powf(1.0 / 2.2) * 255.0) as u8,
                        (base[2].powf(1.0 / 2.2) * 255.0) as u8,
                    ),
                    // The web carries no "bed" marker in the meter line: a
                    // channel routed straight out is said by the position
                    // thumbnail, which is drawn at the destination speaker
                    // and framed in black.
                    detail: None,
                    detail_struck: false,
                    // A dialogue element coded apart has an L, an R and a C
                    // beside the bed's: the stream's tag tells them apart.
                    tag: live.app.channel_tag_of(id).map(view::objects::tag_name),
                    position: Some(direct.map_or([src.x, src.y, src.z], |s| [s.x, s.y, s.z])),
                    spatialize: direct.is_none(),
                    speaker: false,
                    freq_low: None,
                    freq_high: None,
                    fixed: false,
                    virtual_speaker: false,
                    contribution: selected_speaker.and_then(|spk| {
                        contribution_fraction(
                            live.app
                                .object_speaker_gains
                                .get(id)
                                .and_then(|gains| gains.get(spk).copied()),
                            live.app.source_levels.get(id).map(|m| m.rms_dbfs),
                        )
                    }),
                    band_gains: selected_speaker
                        .and_then(|spk| {
                            live.app
                                .object_band_gains
                                .get(id)
                                .map(|bands| band_contributions(bands, spk))
                        })
                        .unwrap_or_default(),
                    // `applyObjectItemColor`: the switch, or a semantic A/B
                    // colour, which shows regardless.
                    colorized: self.settings.object_colors_enabled || semantic,
                    details: show_details.then(|| {
                        let (coords, target, target_hover) = match direct {
                            Some(speaker) => (
                                coordinates(
                                    [speaker.x, speaker.y, speaker.z],
                                    Some([
                                        speaker.azimuth_deg,
                                        speaker.elevation_deg,
                                        speaker.distance_m,
                                    ]),
                                ),
                                format!("→ {}", speaker.id),
                                Some(format!(
                                    "{}: {}",
                                    t("channelEdit.destinationSpeaker"),
                                    speaker.id
                                )),
                            ),
                            None => (
                                coordinates(
                                    [src.x, src.y, src.z],
                                    match &sphere {
                                        Some(frame) => {
                                            let (az, el, r) = crate::host::channels::adm_to_polar(
                                                frame,
                                                [src.x, src.y, src.z],
                                            );
                                            Some([az, el, r])
                                        }
                                        None => src.azimuth_deg.map(|az| {
                                            [
                                                az,
                                                src.elevation_deg.unwrap_or(0.0),
                                                src.distance_m.unwrap_or(0.0),
                                            ]
                                        }),
                                    },
                                ),
                                dominant_speaker(
                                    live.app
                                        .object_band_gains
                                        .get(id)
                                        .and_then(|bands| band.and_then(|b| bands.get(b)))
                                        .filter(|gains| !gains.is_empty())
                                        .or_else(|| live.app.object_speaker_gains.get(id)),
                                    |index| speakers.get(index).map(|s| s.id.clone()),
                                ),
                                None,
                            ),
                        };
                        RowDetails {
                            coords,
                            target,
                            target_hover,
                        }
                    }),
                    size: live.object_sizes.get(id).copied(),
                    moving: live
                        .trails
                        .get(id)
                        .is_some_and(|t| t.points.iter().any(|p| now.duration_since(p.t) < ttl)),
                }
            })
            .collect();
        // Numbered objects keep the stream's order; bed channels take the
        // classic 5.1/7.1 channel order rather than an alphabetical one, and
        // the injected test source sorts last because it is neither.
        let rank = |row: &Row| live.channels.rank(&live.app, &row.label);
        rows.sort_by(|a, b| match (a.id.parse::<u32>(), b.id.parse::<u32>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            (Ok(_), Err(_)) => std::cmp::Ordering::Less,
            (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
            _ => match (rank(a), rank(b)) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                _ => a.id.cmp(&b.id),
            },
        });
        mark_solo(&mut rows);
        rows
    }

    fn speaker_rows(&self) -> Vec<Row> {
        let live = self.host.read();
        // A BRIR set's own loudspeakers: the editable layout's rows (gain,
        // mute) index other speakers, so none is shown or offered.
        let brir = live.app.brir_speakers.is_some();
        // The speakers of a headphone room, virtual or measured: the
        // thumbnail's frame goes dashed, as the scene draws them in wire.
        let virtual_speaker = matches!(
            live.app.render_path(),
            RenderPath::VirtualRoom | RenderPath::MeasuredRoom
        );
        // The contribution overlay answers "where does *this* object go", so it
        // exists only while one is selected.
        let selected = self.selection.object.as_deref();
        let speaker_gains = selected.and_then(|id| live.app.object_speaker_gains.get(id));
        let band_gains = selected.and_then(|id| live.app.object_band_gains.get(id));
        let source_rms = selected
            .and_then(|id| live.app.source_levels.get(id))
            .map(|m| m.rms_dbfs);
        let mut rows: Vec<Row> = live
            .selected_speakers()
            .iter()
            .enumerate()
            .map(|(index, speaker)| {
                let key = index.to_string();
                let gain = (!brir)
                    .then(|| live.app.speaker_gains.get(&key).copied())
                    .flatten();
                Row {
                    id: key.clone(),
                    label: speaker.id.clone(),
                    strip: speaker.id.clone(),
                    strip_icon: None,
                    meter: live.app.speaker_levels.get(&key).cloned(),
                    hold: live.peak_hold(&format!("spk:{key}")),
                    muted: !brir && live.app.speaker_mutes.get(&key).is_some_and(|m| *m != 0),
                    excluded: None,
                    soloed: false,
                    colour: theme::TEXT,
                    detail: gain
                        .filter(|g| (*g - 1.0).abs() > 1e-3)
                        .map(|g| crate::panels::audio::format_linear_as_db(Some(g))),
                    detail_struck: live
                        .measurement_noise
                        .is_some_and(|noise| noise.speaker == index && noise.gain_bypassed),
                    position: Some([speaker.x, speaker.y, speaker.z]),
                    tag: None,
                    spatialize: speaker.spatialize != 0,
                    speaker: true,
                    freq_low: speaker.freq_low,
                    freq_high: speaker.freq_high,
                    fixed: brir,
                    virtual_speaker,
                    // The object's own RMS through this speaker's panning gain
                    // — what it actually contributes, not what it was asked for.
                    contribution: contribution_fraction(
                        speaker_gains.and_then(|gains| gains.get(index).copied()),
                        source_rms,
                    ),
                    size: None,
                    moving: false,
                    colorized: false,
                    details: None,
                    band_gains: band_gains
                        .map(|bands| band_contributions(bands, index))
                        .unwrap_or_default(),
                }
            })
            .collect();
        mark_solo(&mut rows);
        rows
    }

    /// Apply what the row's controls asked for: selection, mute, solo.
    /// Keep the selected row in view for a moment after the selection changed.
    /// It scrolls only when the row is not wholly visible and then only as far
    /// as needed — `block: 'nearest'` — so a row that is already in view does
    /// not move, and scrolling away from it afterwards is not undone.
    fn reveal_selected_row(&self, ui: &Ui, rect: egui::Rect) {
        if self.reveal_until.is_none() {
            return;
        }
        if !ui.clip_rect().contains_rect(rect) {
            ui.scroll_to_rect(rect, None);
        }
    }

    fn apply_row_action(&mut self, action: RowAction, row: &Row, speaker: bool) {
        match action {
            // The drag is bookkept by the caller, which knows the drop target.
            RowAction::None | RowAction::DragStart => {}
            RowAction::Select => {
                let index: Option<usize> = row.id.parse().ok();
                let already = if speaker {
                    self.selection.speaker == index
                } else {
                    self.selection.object.as_deref() == Some(row.id.as_str())
                };
                self.selection = if speaker {
                    Selection {
                        object: None,
                        speaker: (!already).then_some(index).flatten(),
                    }
                } else {
                    Selection {
                        object: (!already).then(|| row.id.clone()),
                        speaker: None,
                    }
                };
            }
            RowAction::Mute => self.set_muted(&row.id, !row.muted, speaker),
            RowAction::Solo => self.solo(&row.id, speaker),
        }
    }

    /// `sendObjectMute` / `sendSpeakerMute` plus the optimistic local write.
    fn set_muted(&mut self, id: &str, muted: bool, speaker: bool) {
        if !speaker && id == OBJECT_TEST_SOURCE_ID {
            // The injected source owns its own muting: it is not addressable
            // by index, so `control_object_mute` would read `NaN`. Stopping
            // the signal while remembering that it was playing is what makes
            // unmuting resume rather than need the transport again.
            gain::set_object_mute_local(&self.host, id, muted);
            self.set_object_test_muted(muted);
            return;
        }
        let Ok(index) = id.parse::<i32>() else {
            return;
        };
        // Each command applies the mute to the model as it sends it; the
        // speaker's goes through the speakers config document.
        if speaker {
            gain::control_speaker_mute(&self.host, index, i32::from(muted));
        } else {
            gain::control_object_mute(&self.host, index, i32::from(muted));
        }
    }

    /// `toggleSolo`: mute everything else, or unmute everything when this
    /// entry is already the only one playing.
    fn solo(&mut self, id: &str, speaker: bool) {
        let ids: Vec<String> = {
            let live = self.host.read();
            if speaker {
                (0..live.selected_speakers().len())
                    .map(|i| i.to_string())
                    .collect()
            } else {
                live.app.sources.keys().cloned().collect()
            }
        };
        if ids.len() <= 1 {
            return;
        }
        let muted_now: Vec<bool> = {
            let live = self.host.read();
            ids.iter()
                .map(|other| {
                    let map = if speaker {
                        &live.app.speaker_mutes
                    } else {
                        &live.app.object_mutes
                    };
                    map.get(other).is_some_and(|m| *m != 0)
                })
                .collect()
        };
        let unmuted: Vec<&String> = ids
            .iter()
            .zip(&muted_now)
            .filter(|(_, muted)| !**muted)
            .map(|(id, _)| id)
            .collect();
        let solo_target = (unmuted.len() == 1).then(|| unmuted[0].clone());

        // What changes, as `(id, muted)`: already soloed, the mutes are
        // lifted; else everything else is muted and this entry is not.
        let unsolo = solo_target.as_deref() == Some(id);
        let changes: Vec<(&String, bool)> = ids
            .iter()
            .zip(&muted_now)
            .filter_map(|(other, &muted)| {
                let wanted = !unsolo && other != id;
                (wanted != muted).then_some((other, wanted))
            })
            .collect();
        if speaker {
            // One message for the lot: the renderer answers each speakers
            // message with the whole state.
            let mutes: Vec<(i32, bool)> = changes
                .iter()
                .filter_map(|(other, muted)| Some((other.parse().ok()?, *muted)))
                .collect();
            gain::control_speaker_mutes(&self.host, &mutes);
        } else {
            for (other, muted) in changes {
                self.set_muted(other, muted, speaker);
            }
        }
        if unsolo {
            return;
        }
        if !speaker {
            self.selection = Selection {
                object: Some(id.to_owned()),
                speaker: None,
            };
        }
    }
}

/// One object's per-band gains *through one speaker*, lowest band first —
/// `getSelectedSourceBandContributions` / `…ForObject` in the web.
///
/// The renderer sends one message per band, each carrying a gain for every
/// speaker (`/meter/object/{id}/band/{b}/gains`), so the table is band-major:
/// `bands[b][speaker]`. Reading it speaker-major — `bands[speaker]` — handed
/// the first few speakers a whole band's worth of gains each, one bar per
/// speaker under generic "band n" labels, and gave every other speaker none.
fn band_contributions(bands: &[Vec<f64>], speaker: usize) -> Vec<f64> {
    bands
        .iter()
        .map(|per_speaker| per_speaker.get(speaker).copied().unwrap_or(0.0))
        .collect()
}

/// What an object puts through a speaker, on the meter's own scale: its RMS
/// through the panning gain, not the gain it was asked for. `None` when the
/// object does not reach the speaker at all.
fn contribution_fraction(gain: Option<f64>, source_rms: Option<f64>) -> Option<f64> {
    let gain = gain.filter(|g| *g > 0.0)?;
    let rms = source_rms?;
    Some(meter_fraction(rms + 20.0 * gain.log10()) as f64)
}

/// `objectBadge` + `applyObjectIdentity`: what an object's vertical badge
/// carries. The strip is sized for codes like FL or TBR, so an object's name
/// is reduced to one: the injected test source is `INJ`, the synthesized
/// objects lose their technical prefix (`Ambience_FL` → FL, `Phantom_L_C` →
/// L·C, `DirectH_FL` → FL↑), and anything else loses a single prefix word.
/// Height and phantom objects show their kind as an icon instead.
fn object_badge(
    id: &str,
    name: &str,
    kind: Option<&str>,
) -> (Option<row_glyphs::BadgeIcon>, String) {
    if id == OBJECT_TEST_SOURCE_ID {
        return (None, "INJ".to_owned());
    }
    let icon = match kind {
        Some("height") => Some(row_glyphs::BadgeIcon::Height),
        Some("phantom") => Some(row_glyphs::BadgeIcon::Phantom),
        _ => None,
    };
    // `^Prefix(.+)$`, case-insensitive: the rest, if there is any.
    let after = |prefix: &str| -> Option<&str> {
        let head = name.get(..prefix.len())?;
        let rest = &name[prefix.len()..];
        (head.eq_ignore_ascii_case(prefix) && !rest.is_empty()).then_some(rest)
    };
    if let Some(rest) = after("Ambience_") {
        return (icon, rest.to_owned());
    }
    if let Some(rest) = after("Height_")
        && let Some(cut) = rest.len().checked_sub("_synth".len())
        && cut > 0
        && rest.is_char_boundary(cut)
        && rest[cut..].eq_ignore_ascii_case("_synth")
    {
        return (icon, rest[..cut].to_owned());
    }
    if let Some(rest) = after("Diffuse_") {
        return (icon, rest.to_owned());
    }
    if let Some(rest) = after("Phantom_") {
        // `Phantom_L_C`: a source localized between two channels.
        return match rest.split_once('_') {
            Some((a, b)) if !a.is_empty() && !b.is_empty() => (icon, format!("{a}·{b}")),
            _ => (icon, rest.to_owned()),
        };
    }
    // The high ring is marked ↑ so its codes stay distinct from the floor's.
    if let Some(rest) = after("DirectH_") {
        return (icon, format!("{rest}↑"));
    }
    if let Some(rest) = after("Direct_") {
        return (icon, rest.to_owned());
    }
    let code = name.split_once('_').map_or(name, |(_, rest)| rest);
    (icon, if code.is_empty() { name } else { code }.to_owned())
}

/// `directFixedSpeakerTarget`: the speaker a fixed channel is routed straight
/// to, if there is one. Both halves are required — `fixed` on its own is a bed
/// channel that is still panned, and an index no layout resolves is not a
/// destination. A row that has one is drawn at *that* speaker and framed in
/// black, because its own coordinates say nothing about where it lands.
fn direct_speaker(fixed: Option<bool>, index: Option<u32>, speakers: usize) -> Option<usize> {
    if fixed != Some(true) {
        return None;
    }
    let index = index? as usize;
    (index < speakers).then_some(index)
}

/// What a row's controls asked for.
enum RowAction {
    None,
    Select,
    Mute,
    Solo,
    /// The id strip was picked up: this row is now the one being reordered.
    DragStart,
}

/// How a row should draw itself.
#[derive(Clone, Copy, Default)]
struct RowState {
    selected: bool,
    /// Being dragged to a new position in the layout.
    dragging: bool,
    /// The renderer reported a clip on this speaker within the last second.
    flash: bool,
}

/// A speaker drop sent to the renderer and not yet reflected in its layout.
pub struct PendingMove {
    from: usize,
    to: usize,
    /// The moved row's name, to recognise it at `to` once the echo lands.
    label: String,
    at: std::time::Instant,
}

/// How long a drop may wait for the renderer's echo before the list goes
/// back to showing whatever the layout says.
const PENDING_MOVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Where a dragged row lands, from the pointer: the number of the other rows
/// whose centre it is below. `centres` are last frame's, in the order shown,
/// with the dragged row among them. Measured against the others only, the
/// slot is stable: the rows after the dragged one sit a row lower, so the
/// pointer has to cross the next row's centre, not its edge, to move it on.
fn drop_slot(rects: &[(usize, egui::Rect)], dragged: usize, pointer_y: f32) -> usize {
    rects
        .iter()
        .filter(|(index, rect)| *index != dragged && rect.center().y < pointer_y)
        .count()
}

/// How long a speaker row takes to slide to a new place.
const ROW_SLIDE: f32 = 0.15;

/// One animation key per row, following the speaker's name: the nth row of a
/// name keeps its key however the list is ordered or renumbered.
fn row_keys(rows: &[Row]) -> Vec<egui::Id> {
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let nth = rows[..i].iter().filter(|r| r.label == row.label).count();
            egui::Id::unique(("speaker-row-slide", row.label.as_str(), nth))
        })
        .collect()
}

/// The display order of `len` rows with row `from` moved to position `to`.
fn reordered(len: usize, from: usize, to: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).filter(|i| *i != from).collect();
    if from < len {
        order.insert(to.min(order.len()), from);
    }
    order
}

/// While a row is dragged near the top or bottom of the visible list, scroll
/// towards that edge, faster the closer the pointer is to it.
fn autoscroll(ui: &mut Ui, pointer_y: f32) {
    const EDGE: f32 = 32.0;
    let view = ui.clip_rect();
    let delta = if pointer_y < view.top() + EDGE {
        (view.top() + EDGE - pointer_y).min(EDGE)
    } else if pointer_y > view.bottom() - EDGE {
        -(pointer_y - (view.bottom() - EDGE)).min(EDGE)
    } else {
        0.0
    };
    if delta != 0.0 {
        ui.scroll_with_delta(vec2(0.0, delta * 0.5));
        ui.ctx().request_repaint();
    }
}

/// `getSoloTarget`: with more than one entry and exactly one of them not
/// muted, that one is soloed and its S is lit.
fn mark_solo(rows: &mut [Row]) {
    if rows.len() <= 1 {
        return;
    }
    let mut unmuted = rows.iter().enumerate().filter(|(_, row)| !row.muted);
    let Some((target, _)) = unmuted.next() else {
        return;
    };
    if unmuted.next().is_some() {
        return;
    }
    rows[target].soloed = true;
}

/// `.info-item.is-muted`: a muted row fades to this, squares and badge
/// included. The web's `.is-dimmed` (0.45, the rows that are not the solo
/// target) never shows on its own: those rows are muted, and this wins.
const MUTED_OPACITY: f32 = 0.35;
/// The level readout's column, the web's `8ch` of tabular monospace.
const READOUT_W: f32 = 48.0;
/// One `.toggle-btn` square.
const TOGGLE_W: f32 = 20.0;

/// How long a clip lights a row's id strip. Repeat clips restart it rather
/// than stacking, so a run of them reads as one continuous warning.
const CLIP_FLASH: std::time::Duration = std::time::Duration::from_millis(1000);

/// One `.info-item`: id strip, glyphs, meter, readout, M and S. Returns what
/// the row asked for and where it was drawn, so the caller can use it as a
/// drop target.
fn list_row(
    ui: &mut Ui,
    list: &str,
    row: &Row,
    state: RowState,
    cutoffs: &[f64],
) -> (RowAction, egui::Rect) {
    let mut action = RowAction::None;
    let fill = if state.dragging {
        Color32::from_rgba_unmultiplied(72, 140, 92, 140)
    } else if state.selected {
        Color32::from_rgba_unmultiplied(46, 110, 64, 115)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 10)
    };
    let stroke = if state.dragging {
        egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(120, 225, 150, 166))
    } else if state.selected {
        egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(90, 200, 120, 89))
    } else {
        egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 20))
    };
    // The row is a click target for selection, as in the web. It is sensed by
    // the ui the frame is drawn in, not by the frame: a ui's sense is
    // registered beneath its children, so the M and S squares and the badge
    // take their own clicks and the row gets the rest. The frame's response
    // is created after the content, on top of it, and took the squares'
    // clicks for the row.
    let response = ui
        .scope_builder(
            egui::UiBuilder::new()
                .id_salt(("row", list, row.id.as_str()))
                .sense(Sense::click()),
            |ui| {
                if row.muted || row.excluded.is_some() {
                    ui.multiply_opacity(MUTED_OPACITY);
                }
                egui::Frame::new()
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(theme::CONTROL_RADIUS)
                    .inner_margin(egui::Margin::symmetric(7, 4))
                    .show(ui, |ui| {
                        row_body(ui, list, row, state, cutoffs, &mut action)
                    });
            },
        )
        .response;
    // Faded with its M off: the note says what silences it.
    let response = match row.excluded {
        Some(why) if !row.muted => response.on_hover_text(t(why)),
        _ => response,
    };
    if response.clicked() && matches!(action, RowAction::None) {
        action = RowAction::Select;
    }
    (action, response.rect)
}

/// What a row's frame holds: the badge down its left, then the tag line, the
/// details line, the meter line and the band bars.
fn row_body(
    ui: &mut Ui,
    list: &str,
    row: &Row,
    state: RowState,
    cutoffs: &[f64],
    action: &mut RowAction,
) {
    let mut strip_rect = egui::Rect::NOTHING;
    ui.horizontal(|ui| {
        // The badge spans the whole row, band bars included, so its shapes
        // are reserved here and filled in once the content below has been
        // laid out and its height is known.
        let slot = ui.painter().add(egui::Shape::Noop);
        let (reserved, _) = ui.allocate_exact_size(vec2(row_glyphs::STRIP_W, 0.0), Sense::hover());
        let content = ui
            .vertical(|ui| {
                if let Some(tag) = &row.tag {
                    tag_line(ui, tag);
                }
                if let Some(details) = &row.details {
                    details_line(ui, details);
                }
                row_line(ui, row, action);
                if !row.band_gains.is_empty() {
                    row_glyphs::band_bars(ui, cutoffs, &row.band_gains);
                }
            })
            .response
            .rect;
        strip_rect = egui::Rect::from_min_max(
            egui::pos2(reserved.left(), content.top()),
            egui::pos2(reserved.right(), content.bottom()),
        );
        let state = if state.flash {
            row_glyphs::StripState::Clipping
        } else if row.moving {
            row_glyphs::StripState::Moving
        } else {
            row_glyphs::StripState::Rest
        };
        ui.painter().set(
            slot,
            egui::Shape::Vec(row_glyphs::id_strip(
                ui,
                strip_rect,
                &row.strip,
                row.strip_icon,
                row.colorized.then_some(row.colour),
                state,
            )),
        );
    });
    // The badge is the drag handle, as in the web. It sits over the row, so a
    // plain click on it is its own, and selects as one on the row does.
    // The id is spelled out rather than derived from the ui, because the
    // three lists number their rows from zero independently and would
    // otherwise ask egui for the same widget twice in one frame.
    let strip = ui.interact(
        strip_rect,
        egui::Id::unique(("row-strip", list, row.id.as_str())),
        if row.speaker && !row.fixed {
            Sense::click_and_drag()
        } else {
            Sense::click()
        },
    );
    if strip.drag_started() {
        *action = RowAction::DragStart;
    } else if strip.clicked() {
        *action = RowAction::Select;
    }
    if row.speaker && !row.fixed {
        if strip.hovered() && !strip.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        strip.on_hover_text("Drag to reorder");
    } else if let Some(tag) = &row.tag {
        // A tagged channel says whose it is, icon or not.
        strip.on_hover_text(format!("{tag} · {}", row.label));
    } else if row.strip_icon.is_some() {
        // The name hides behind the icon, so it shows on hover.
        strip.on_hover_text(&row.label);
    }
}

/// The channel tag's name, on a line of its own: the meter line's columns
/// are fixed and its meter takes what they leave, so a name there, which the
/// stream chooses and can be any length, would be taken out of the meter.
/// Here it is cut to the row's width, and egui shows it whole on hover.
fn tag_line(ui: &mut Ui, tag: &str) -> egui::Response {
    ui.scope(|ui| {
        // Small text, not a control: a text line's height, as the details
        // line has.
        ui.spacing_mut().interact_size.y = 12.0;
        ui.add(
            egui::Label::new(
                RichText::new(tag)
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_MUTED),
            )
            .truncate()
            .selectable(false),
        )
    })
    .inner
}

/// `.object-head`: the coordinates on the left, cut short when the row is
/// narrow, and the target speaker kept whole on the right.
fn details_line(ui: &mut Ui, details: &RowDetails) {
    ui.scope(|ui| {
        // The line is 9–10 px text, not a control: it takes a text line's
        // height rather than a button's.
        ui.spacing_mut().interact_size.y = 12.0;
        widgets::label_row(
            ui,
            RichText::new(&details.coords)
                .monospace()
                .size(9.0)
                .color(theme::TEXT_DIM),
            |ui| {
                let target = ui.add(
                    egui::Label::new(
                        RichText::new(&details.target)
                            .size(theme::FONT_SIZE_SMALL)
                            .color(Color32::from_rgb(0xb9, 0xc7, 0xd8)),
                    )
                    .selectable(false),
                );
                if let Some(hover) = &details.target_hover {
                    target.on_hover_text(hover);
                }
            },
        );
    });
}

/// `decomposePosition`, laid out as `.object-coords`' grid: three cartesian
/// columns, a bar, three polar ones. `polar` is the renderer's own reading
/// when it sent one; otherwise it is derived from the cartesian position.
fn coordinates(xyz: [f64; 3], polar: Option<[f64; 3]>) -> String {
    let [x, y, z] = xyz;
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return "x:— y:— z:— | az:— el:— r:—".to_owned();
    }
    let [az, el, r] = polar.unwrap_or_else(|| {
        let planar = (x * x + y * y).sqrt();
        [
            x.atan2(y).to_degrees(),
            z.atan2(planar).to_degrees(),
            (x * x + y * y + z * z).sqrt(),
        ]
    });
    format!(
        "{:<7}{:<7}{:<7}| {:<10}{:<10}{}",
        format!("x:{x:.1}"),
        format!("y:{y:.1}"),
        format!("z:{z:.1}"),
        format!("az:{az:.1}"),
        format!("el:{el:.1}"),
        format!("r:{r:.2}"),
    )
}

/// `getObjectDominantSpeakerText`: the speaker taking the largest gain, and
/// that gain in dB — or a dash when nothing reaches any speaker.
fn dominant_speaker(gains: Option<&Vec<f64>>, name_of: impl Fn(usize) -> Option<String>) -> String {
    // The first of equal gains, as the web's `gain <= bestGain` skip keeps
    // it: a bass-managed channel sends as much to the LFE as to its own
    // speaker, and `max_by` would name the LFE, the last of the two.
    let best = gains.and_then(|gains| {
        gains
            .iter()
            .enumerate()
            .filter(|(_, g)| g.is_finite())
            .fold(None, |best: Option<(usize, &f64)>, (i, g)| match best {
                Some((_, b)) if g <= b => best,
                _ => Some((i, g)),
            })
    });
    match best {
        Some((index, &gain)) if gain > 0.0 => {
            let name = name_of(index).unwrap_or_else(|| index.to_string());
            format!(
                "{name} {}",
                crate::panels::audio::format_linear_as_db(Some(gain))
            )
        }
        _ => "—".to_owned(),
    }
}

/// `.meter-row`: the web's grid `auto [auto] 8ch 1fr [32px] auto`, i.e. the
/// position thumbnail, the crossover glyph on speakers only, the level
/// readout, the meter taking the slack, the object's size gauges, then M and S.
fn row_line(ui: &mut Ui, row: &Row, action: &mut RowAction) {
    ui.horizontal(|ui| {
        if let Some(position) = row.position {
            row_glyphs::position_icon(ui, position, row.spatialize, row.virtual_speaker);
        }
        if row.speaker {
            row_glyphs::filter_icon(ui, row.freq_low, row.freq_high);
        }
        let rms = row.meter.as_ref().map_or(METER_DB_MIN, |m| m.rms_dbfs);
        ui.add_sized(
            vec2(READOUT_W, ui.spacing().interact_size.y),
            egui::Label::new(
                RichText::new(format!("{rms:.1} dB"))
                    .monospace()
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_MUTED),
            )
            .selectable(false),
        );
        // The web's `1fr`: the meter takes whatever the fixed columns to its
        // right leave. Those are placed first, right to left, and the meter is
        // handed the remainder — measuring them by hand instead would make the
        // row overflow whenever the guess came up short, which widens the
        // scroll area, which widens the next row's slack, and the list fans out
        // as it goes down.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !row.fixed {
                if toggle_letter(ui, "S", row.soloed).clicked() {
                    *action = RowAction::Solo;
                }
                if toggle_letter(ui, "M", row.muted).clicked() {
                    *action = RowAction::Mute;
                }
            }
            if let Some(size) = row.size {
                row_glyphs::size_gauges(ui, size);
            }
            if let Some(detail) = &row.detail {
                let mut text = RichText::new(detail)
                    .size(theme::FONT_SIZE_SMALL)
                    .color(theme::TEXT_MUTED);
                if row.detail_struck {
                    text = text.strikethrough();
                }
                let label = ui.label(text);
                if row.detail_struck {
                    label.on_hover_text(t("speaker.gainBypassed"));
                }
            }
            let peak = row.meter.as_ref().map_or(METER_DB_MIN, |m| m.peak_dbfs);
            let hold = row.hold.unwrap_or(peak);
            crate::ui::meter::level_meter_sized(
                ui,
                ui.available_width(),
                meter_fraction(peak),
                (hold > METER_DB_MIN).then(|| meter_fraction(hold)),
                hold >= 0.0,
                row.contribution.map(|c| c as f32),
            );
        });
    });
}

/// The `.toggle-btn` M / S squares of a row.
fn toggle_letter(ui: &mut Ui, letter: &str, active: bool) -> egui::Response {
    let text = RichText::new(letter)
        .size(theme::FONT_SIZE_SMALL)
        .color(if active {
            Color32::WHITE
        } else {
            theme::TEXT_MUTED
        });
    ui.add(
        egui::Button::new(text)
            .min_size(vec2(20.0, 18.0))
            .fill(if active {
                Color32::from_rgba_unmultiplied(255, 255, 255, 51)
            } else {
                theme::FILL
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        band_contributions, contribution_fraction, coordinates, direct_speaker, dominant_speaker,
        object_badge,
    };

    /// While "mute static objects" is on the slider shows the renderer's
    /// hold, set by whichever client; off, the Studio's own.
    #[test]
    fn the_hold_shown_is_the_renderers_while_on() {
        assert_eq!(super::shown_hold(true, 1200.0, 250.0), 1200.0);
        assert_eq!(super::shown_hold(false, 1200.0, 250.0), 250.0);
    }
    use crate::panels::row_glyphs::BadgeIcon;

    /// `getSoloTarget`: the one row left unmuted among several is the solo
    /// target, lit. Two unmuted, or a single row, is no solo at all.
    #[test]
    fn the_only_unmuted_row_of_several_is_soloed() {
        use super::{Row, mark_solo};
        let row = |id: &str, muted: bool| Row {
            id: id.to_owned(),
            label: id.to_owned(),
            meter: None,
            hold: None,
            muted,
            excluded: None,
            soloed: false,
            colour: egui::Color32::WHITE,
            detail: None,
            detail_struck: false,
            tag: None,
            position: None,
            spatialize: true,
            speaker: true,
            freq_low: None,
            freq_high: None,
            fixed: false,
            virtual_speaker: false,
            contribution: None,
            band_gains: Vec::new(),
            size: None,
            moving: false,
            strip: id.to_owned(),
            strip_icon: None,
            colorized: false,
            details: None,
        };
        let soloed = |rows: &[Row]| -> Vec<bool> { rows.iter().map(|r| r.soloed).collect() };

        let mut rows = vec![row("0", true), row("1", false), row("2", true)];
        mark_solo(&mut rows);
        assert_eq!(soloed(&rows), [false, true, false]);

        let mut rows = vec![row("0", false), row("1", false), row("2", true)];
        mark_solo(&mut rows);
        assert_eq!(soloed(&rows), [false; 3]);

        let mut rows = vec![row("0", false)];
        mark_solo(&mut rows);
        assert_eq!(soloed(&rows), [false]);

        let mut rows = vec![row("0", true), row("1", true)];
        mark_solo(&mut rows);
        assert_eq!(soloed(&rows), [false; 2]);
    }

    /// The M and S squares of a row take their own clicks; a click anywhere
    /// else on the row selects it. The row's click sense sits beneath its
    /// squares: the frame's response, registered after the content, used to
    /// sit over them and take every click for the row.
    #[test]
    fn the_squares_of_a_row_take_their_own_clicks() {
        check_row_clicks(true);
        check_row_clicks(false);
    }

    /// A channel tag's name is the stream's and can be any length. It has a
    /// line of its own, cut to the row's width, so that the meter line keeps
    /// the room it has on an untagged row down to the narrowest panel.
    #[test]
    fn a_long_tag_is_cut_to_the_row_and_leaves_the_meter_line_alone() {
        use super::{Row, RowState, list_row, tag_line};
        const TAG: &str = "Dialogue, original version with the director's commentary (fr)";
        let row = |tag: Option<&str>| Row {
            id: "12".to_owned(),
            label: "L".to_owned(),
            meter: None,
            hold: None,
            muted: false,
            excluded: None,
            soloed: false,
            colour: egui::Color32::WHITE,
            detail: None,
            detail_struck: false,
            tag: tag.map(str::to_owned),
            position: Some([0.0, 1.0, 0.0]),
            spatialize: true,
            speaker: false,
            freq_low: None,
            freq_high: None,
            fixed: false,
            virtual_speaker: false,
            contribution: None,
            band_gains: Vec::new(),
            size: None,
            moving: false,
            strip: "L".to_owned(),
            strip_icon: None,
            colorized: false,
            details: None,
        };
        // The narrowest the side panels go.
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220.0, 100.0));
        let ctx = egui::Context::default();
        let run = |add: &mut dyn FnMut(&mut egui::Ui)| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| add(ui),
            );
            output.textures_delta.clear();
        };
        let mut plain = egui::Rect::NOTHING;
        let mut tagged = egui::Rect::NOTHING;
        run(&mut |ui| plain = list_row(ui, "plain", &row(None), RowState::default(), &[]).1);
        run(&mut |ui| {
            tagged = list_row(ui, "tagged", &row(Some(TAG)), RowState::default(), &[]).1;
        });
        // The tagged row is as wide as the plain one, inside the panel, and
        // one line taller: nothing was taken from the meter line.
        assert_eq!(tagged.left(), plain.left());
        assert_eq!(tagged.right(), plain.right());
        assert!(tagged.right() <= screen.right(), "{tagged:?}");
        assert!(tagged.height() > plain.height(), "{tagged:?} vs {plain:?}");

        // The name itself stops where its line does.
        let mut line = egui::Rect::NOTHING;
        let mut room = 0.0;
        let mut whole = 0.0;
        run(&mut |ui| {
            room = ui.available_width();
            whole = ui
                .painter()
                .layout_no_wrap(
                    TAG.to_owned(),
                    egui::FontId::proportional(crate::ui::theme::FONT_SIZE_SMALL),
                    egui::Color32::WHITE,
                )
                .size()
                .x;
            line = tag_line(ui, TAG).rect;
        });
        assert!(
            whole > room,
            "the name must be too long for the test: {whole} <= {room}"
        );
        assert!(line.width() <= room, "{line:?} in {room}");
    }

    fn check_row_clicks(speaker: bool) {
        use super::{Row, RowAction, RowState, list_row};
        let row = Row {
            id: "3".to_owned(),
            label: "Ls".to_owned(),
            meter: None,
            hold: None,
            muted: false,
            excluded: None,
            soloed: false,
            colour: egui::Color32::WHITE,
            detail: None,
            detail_struck: false,
            tag: None,
            position: None,
            spatialize: true,
            speaker,
            freq_low: None,
            freq_high: None,
            fixed: false,
            virtual_speaker: false,
            contribution: None,
            band_gains: Vec::new(),
            size: None,
            moving: false,
            strip: "Ls".to_owned(),
            strip_icon: None,
            colorized: false,
            details: None,
        };
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(360.0, 100.0));
        let run = |events: Vec<egui::Event>| {
            let mut out = (RowAction::None, egui::Rect::NOTHING);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    out = list_row(ui, "test", &row, RowState::default(), &[]);
                },
            );
            // Nothing paints here; egui still wants its font atlas taken.
            output.textures_delta.clear();
            out
        };
        let rect = run(Vec::new()).1;
        let name = |action: RowAction| match action {
            RowAction::None => "none",
            RowAction::Select => "select",
            RowAction::Mute => "mute",
            RowAction::Solo => "solo",
            RowAction::DragStart => "drag",
        };
        // A click at `x`, halfway down the row: move there, press, release.
        let click = |x: f32| {
            let pos = egui::pos2(x, rect.center().y);
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            run(vec![egui::Event::PointerMoved(pos)]);
            run(vec![button(true)]);
            name(run(vec![button(false)]).0)
        };
        // Walk across the whole row, including the dB text: only M/S
        // consume their clicks; all readouts and the badge select the row.
        let mut seen: Vec<&str> = Vec::new();
        let mut x = rect.right() - 2.0;
        while x > rect.left() + 2.0 {
            let hit = click(x);
            if seen.last() != Some(&hit) {
                seen.push(hit);
            }
            x -= 2.0;
        }
        let first = |hit: &str| {
            seen.iter()
                .position(|h| *h == hit)
                .unwrap_or_else(|| panic!("no {hit} in {seen:?}"))
        };
        assert!(first("solo") < first("mute"), "{seen:?}");
        let meter = seen.iter().rposition(|h| *h == "select").expect("a select");
        assert!(first("mute") < meter, "{seen:?}");
        assert!(
            !seen.contains(&"none") && !seen.contains(&"drag"),
            "{seen:?}"
        );
    }

    #[test]
    fn a_dragged_row_lands_below_the_centres_it_has_passed() {
        use super::{drop_slot, reordered};
        // Four rows 10 high, row 1 picked up and shown at slot 1.
        let row = |i: usize, top: f32| {
            (
                i,
                egui::Rect::from_min_size(egui::pos2(0.0, top), egui::vec2(100.0, 10.0)),
            )
        };
        let centres = [row(0, 0.0), row(1, 10.0), row(2, 20.0), row(3, 30.0)];
        assert_eq!(drop_slot(&centres, 1, 12.0), 1);
        // Crossing row 2's centre moves it past row 2, not its edge.
        assert_eq!(drop_slot(&centres, 1, 24.0), 1);
        assert_eq!(drop_slot(&centres, 1, 26.0), 2);
        assert_eq!(drop_slot(&centres, 1, 100.0), 3);
        assert_eq!(drop_slot(&centres, 1, -5.0), 0);
        assert_eq!(reordered(4, 1, 3), vec![0, 2, 3, 1]);
        assert_eq!(reordered(4, 3, 0), vec![3, 0, 1, 2]);
        assert_eq!(reordered(4, 2, 2), vec![0, 1, 2, 3]);
        // A slot past the end clamps to the end.
        assert_eq!(reordered(3, 0, 9), vec![1, 2, 0]);
    }

    #[test]
    fn coordinates_read_as_the_web_grid_and_derive_the_polar_side() {
        let line = coordinates([0.0, 1.0, 0.0], None);
        assert_eq!(line, "x:0.0  y:1.0  z:0.0  | az:0.0    el:0.0    r:1.00");
        // The renderer's own polar reading wins over a derived one.
        let line = coordinates([1.0, 0.0, 0.0], Some([-30.0, 15.0, 2.5]));
        assert!(line.ends_with("| az:-30.0  el:15.0   r:2.50"), "{line}");
        assert!(coordinates([f64::NAN, 0.0, 0.0], None).starts_with("x:—"));
    }

    #[test]
    fn the_dominant_speaker_is_the_largest_gain_or_a_dash() {
        let names = ["L", "R"];
        let name_of = |i: usize| names.get(i).map(|n| n.to_string());
        assert_eq!(
            dominant_speaker(Some(&vec![0.1, 0.5]), name_of),
            "R -6.0 dB"
        );
        assert_eq!(dominant_speaker(Some(&vec![0.0, 0.0]), name_of), "—");
        assert_eq!(dominant_speaker(None, name_of), "—");
        // Equal gains name the first: a bass-managed L sends 1.0 to FL and
        // to the LFE, and its speaker is FL.
        let names = ["FL", "LFE"];
        let name_of = |i: usize| names.get(i).map(|n| n.to_string());
        assert_eq!(
            dominant_speaker(Some(&vec![1.0, 1.0]), name_of),
            "FL 0.0 dB"
        );
        let names = ["L", "R"];
        let name_of = |i: usize| names.get(i).map(|n| n.to_string());
        // A gain past the layout's end still names its index.
        assert_eq!(
            dominant_speaker(Some(&vec![0.0, 0.0, 1.0]), name_of),
            "2 0.0 dB"
        );
    }

    /// The web's own examples, from the comments of `objectBadge`.
    #[test]
    fn a_badge_carries_a_short_code() {
        let code = |name: &str| object_badge("7", name, None).1;
        assert_eq!(code("Ambience_FL"), "FL");
        assert_eq!(code("Height_Ls_synth"), "Ls");
        assert_eq!(code("Diffuse_TFL"), "TFL");
        assert_eq!(code("Phantom_L_C"), "L·C");
        assert_eq!(code("Phantom_C"), "C");
        assert_eq!(code("DirectH_FL"), "FL↑");
        assert_eq!(code("Direct_FL"), "FL");
        assert_eq!(code("Obj_12"), "12");
        assert_eq!(code("LFE"), "LFE");
        // Case-insensitive, as the web's `/i`.
        assert_eq!(code("ambience_fl"), "fl");
    }

    /// The injected test source's name is a sentence; its badge is a code.
    #[test]
    fn the_test_source_is_inj() {
        let id = crate::panels::object_test::OBJECT_TEST_SOURCE_ID;
        assert_eq!(
            object_badge(id, "Objet de test", None),
            (None, "INJ".to_owned())
        );
    }

    /// Height and phantom objects show their kind as an icon.
    #[test]
    fn synthesized_kinds_get_an_icon() {
        assert_eq!(
            object_badge("3", "Height_Ls_synth", Some("height")).0,
            Some(BadgeIcon::Height)
        );
        assert_eq!(
            object_badge("4", "Phantom_L_C", Some("phantom")).0,
            Some(BadgeIcon::Phantom)
        );
        assert_eq!(object_badge("5", "Obj_5", Some("object")).0, None);
    }

    /// The table is band-major: one entry per band, each a gain per speaker.
    /// A speaker gets one bar per *band*, however many speakers there are.
    #[test]
    fn band_gains_are_read_through_one_speaker() {
        let bands = vec![
            vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
            vec![0.7, 0.8, 0.9, 1.0, 0.0, 0.25],
        ];
        assert_eq!(band_contributions(&bands, 1), vec![0.2, 0.8]);
        // Past the first few speakers too — the old read gave them nothing.
        assert_eq!(band_contributions(&bands, 5), vec![0.6, 0.25]);
        // A band that did not report this speaker reads as silence, not a gap.
        let ragged = vec![vec![0.5, 0.5], vec![0.5]];
        assert_eq!(band_contributions(&ragged, 1), vec![0.5, 0.0]);
    }

    /// A gain of zero, or no level to scale, is no contribution at all.
    #[test]
    fn an_object_that_does_not_reach_the_speaker_contributes_nothing() {
        assert_eq!(contribution_fraction(Some(0.0), Some(-20.0)), None);
        assert_eq!(contribution_fraction(Some(0.5), None), None);
        assert_eq!(contribution_fraction(None, Some(-20.0)), None);
        // Unity gain leaves the object's own level where it is.
        let unity = contribution_fraction(Some(1.0), Some(-6.0)).unwrap();
        assert!((unity - f64::from(super::meter_fraction(-6.0))).abs() < 1e-9);
    }

    /// The web takes the destination only when the channel is fixed *and*
    /// carries an index a layout can resolve.
    #[test]
    fn a_direct_channel_needs_both_halves() {
        assert_eq!(direct_speaker(Some(true), Some(3), 8), Some(3));
        assert_eq!(direct_speaker(Some(true), None, 8), None, "no index");
        assert_eq!(direct_speaker(None, Some(3), 8), None, "not fixed");
        assert_eq!(direct_speaker(Some(false), Some(3), 8), None, "panned");
    }

    /// A layout change can leave an index pointing past the end; the row then
    /// falls back to the object's own position rather than drawing nothing.
    #[test]
    fn an_index_past_the_layout_is_not_a_destination() {
        assert_eq!(direct_speaker(Some(true), Some(8), 8), None);
        assert_eq!(direct_speaker(Some(true), Some(7), 8), Some(7));
        assert_eq!(direct_speaker(Some(true), Some(0), 0), None);
    }
}
