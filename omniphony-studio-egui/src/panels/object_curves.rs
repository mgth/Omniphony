//! The smooth object paths group of the renderer panel: the `object_curves`
//! option and what becomes of it (`docs/object-curves.md`).

use egui::{RichText, Ui};

use crate::host::commands::{SharedState, engine};
use crate::i18n::t;
use crate::model::app_state::ObjectCurves;
use crate::ui::group::Group;
use crate::ui::widgets;

const IDLE: &str = "renderer.objectCurvesIdle";
const ACTIVE: &str = "renderer.objectCurvesActive";

/// Bar: whether slow object movements are redrawn without the steps of the
/// grid they were delivered on, on every path. Inset, while it is on: what
/// becomes of it, which depends on the player and on what plays. Drawn only
/// for a renderer that declares the option.
pub fn group(ui: &mut Ui, host: &SharedState) {
    let (mut on, state) = {
        let live = host.read();
        if !live.declares_option("object_curves") {
            return;
        }
        (
            live.option_bool("object_curves").unwrap_or(false),
            live.app.object_curves,
        )
    };
    let note = note_key(on, state);
    let mut toggled = false;
    Group::new(t("renderer.objectCurvesLabel"))
        .help("help.objectCurves")
        .actions(|ui| {
            toggled = widgets::switch(ui, &mut on, t("renderer.objectCurvesLabel")).changed();
        })
        .show(ui, |ui| match note {
            // These two take turns while a film plays: whichever shows, the
            // sections below stay where they are.
            Some(key @ (IDLE | ACTIVE)) => note_in_room_of(ui, t(key), &[t(IDLE), t(ACTIVE)]),
            Some(key) => widgets::note(ui, t(key)),
            None => {}
        });
    if toggled {
        engine::control_option(host, "object_curves".to_owned(), serde_json::json!(on));
    }
}

/// What to say of the option: nothing while it is off, nor of a state this
/// Studio does not know or that the renderer has not sent.
fn note_key(on: bool, state: Option<ObjectCurves>) -> Option<&'static str> {
    match state.filter(|_| on)? {
        ObjectCurves::Unsupported => Some("renderer.objectCurvesUnsupported"),
        ObjectCurves::LiveInput => Some("renderer.objectCurvesLiveInput"),
        ObjectCurves::Idle => Some(IDLE),
        ObjectCurves::Active => Some(ACTIVE),
        ObjectCurves::Off | ObjectCurves::Unknown => None,
    }
}

/// `text` as a [`widgets::note`], as tall as the tallest of `all` would be.
fn note_in_room_of(ui: &mut Ui, text: &str, all: &[&str]) {
    let width = ui.available_width();
    let tallest = all
        .iter()
        .map(|text| {
            egui::WidgetText::from(RichText::new(*text).size(crate::ui::theme::FONT_SIZE_SMALL))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Wrap),
                    width,
                    egui::TextStyle::Body,
                )
                .size()
                .y
        })
        .fold(0.0, f32::max);
    ui.scope(|ui| {
        ui.set_min_height(tallest);
        widgets::note(ui, text);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::SharedLive;
    use crate::ui::profile_edits::test_host;

    /// One frame of `draw` in a ui `width` points wide with the Studio's
    /// fonts; what it took.
    fn frame(
        ctx: &egui::Context,
        width: f32,
        events: Vec<egui::Event>,
        mut draw: impl FnMut(&mut Ui),
    ) -> egui::Rect {
        let mut drawn = egui::Rect::NOTHING;
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.allocate_ui(egui::vec2(width, f32::INFINITY), |ui| {
                ui.set_max_width(width);
                draw(ui);
                drawn = ui.min_rect();
            });
        });
        output.textures_delta.clear();
        drawn
    }

    fn context() -> egui::Context {
        let ctx = egui::Context::default();
        crate::ui::theme::install(&ctx);
        ctx
    }

    fn declare(live: &SharedLive, on: bool, state: Option<ObjectCurves>) {
        let mut live = live.lock().unwrap();
        live.options_schema = Some(serde_json::json!([{"key": "object_curves"}]));
        live.set_option("object_curves", serde_json::json!(on));
        live.app.object_curves = state;
    }

    #[test]
    fn a_state_is_told_only_while_the_option_is_on() {
        use ObjectCurves::*;
        for (state, key) in [
            (Some(Unsupported), Some("renderer.objectCurvesUnsupported")),
            (Some(LiveInput), Some("renderer.objectCurvesLiveInput")),
            (Some(Idle), Some("renderer.objectCurvesIdle")),
            (Some(Active), Some("renderer.objectCurvesActive")),
            (Some(Off), None),
            (Some(Unknown), None),
            (None, None),
        ] {
            assert_eq!(note_key(true, state), key, "{state:?}");
            assert_eq!(note_key(false, state), None, "{state:?}, off");
        }
    }

    /// A renderer that does not have the option gets no group for it.
    #[test]
    fn nothing_is_drawn_for_a_renderer_without_the_option() {
        let (host, live, _rx) = test_host::new();
        let ctx = context();
        assert_eq!(
            frame(&ctx, 300.0, vec![], |ui| group(ui, &host)).height(),
            0.0
        );
        declare(&live, false, None);
        assert!(frame(&ctx, 300.0, vec![], |ui| group(ui, &host)).height() > 0.0);
    }

    /// The switch asks for the other value, both ways.
    #[test]
    fn a_click_sends_the_other_value() {
        for on in [false, true] {
            let (host, live, rx) = test_host::new();
            declare(&live, on, Some(ObjectCurves::Idle));
            let ctx = context();
            let run = |events| frame(&ctx, 300.0, events, |ui| group(ui, &host));
            run(vec![]);
            // The bar places its actions first: the first Tab is the switch.
            run(vec![key(egui::Key::Tab)]);
            run(vec![]);
            run(vec![key(egui::Key::Space)]);
            let sent = test_host::sent(&rx);
            engine::control_option(&host, "object_curves".to_owned(), serde_json::json!(!on));
            assert_eq!(sent, test_host::sent(&rx), "from {on}");
            assert_eq!(sent.len(), 1);
        }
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

    /// The two states a film goes back and forth between take the same room,
    /// in every language and at every width: what is below them does not move
    /// on its own.
    #[test]
    fn a_movement_that_comes_or_ends_moves_nothing_below() {
        let ctx = context();
        // The fonts are there from the second frame on.
        frame(&ctx, 300.0, vec![], |_| {});
        let mut differ_alone = 0;
        for (locale, texts) in [
            ("en", include_str!("../../i18n/en.json")),
            ("fr", include_str!("../../i18n/fr.json")),
            ("de", include_str!("../../i18n/de.json")),
            ("ja", include_str!("../../i18n/ja.json")),
            ("es", include_str!("../../i18n/es.json")),
            ("it", include_str!("../../i18n/it.json")),
            ("pt-BR", include_str!("../../i18n/pt-BR.json")),
            ("zh-CN", include_str!("../../i18n/zh-CN.json")),
        ] {
            let texts: serde_json::Value = serde_json::from_str(texts).unwrap();
            let both = [IDLE, ACTIVE].map(|key| texts[key].as_str().unwrap());
            for width in (150..=440).step_by(10) {
                let height = |draw: &dyn Fn(&mut Ui)| {
                    frame(&ctx, width as f32, vec![], |ui| draw(ui)).height()
                };
                let alone = both.map(|text| height(&|ui| widgets::note(ui, text)));
                let kept = both.map(|text| height(&|ui| note_in_room_of(ui, text, &both)));
                differ_alone += usize::from(alone[0] != alone[1]);
                assert_eq!(kept[0], kept[1], "{locale} at {width}");
                assert_eq!(kept[0], alone[0].max(alone[1]), "{locale} at {width}");
            }
        }
        assert!(differ_alone > 0, "nothing was tested");
    }

    /// The group itself, as a film goes from one state to the other.
    #[test]
    fn the_group_keeps_its_height_while_a_film_plays() {
        let (host, live, _rx) = test_host::new();
        let ctx = context();
        frame(&ctx, 300.0, vec![], |_| {});
        for width in (crate::ui::layout::MIN_WIDTH as usize..=440).step_by(10) {
            let [idle, active] = [ObjectCurves::Idle, ObjectCurves::Active].map(|state| {
                declare(&live, true, Some(state));
                frame(&ctx, width as f32, vec![], |ui| group(ui, &host)).height()
            });
            assert_eq!(idle, active, "at {width}");
        }
    }
}
