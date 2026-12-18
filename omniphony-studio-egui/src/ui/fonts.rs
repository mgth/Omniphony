//! Where glyphs come from, in order: egui's bundled faces, the `--cjk-font`
//! face when one is given, the system face that draws Han text in the UI
//! language, then whatever the system's own font fallback finds.
//!
//! Han characters are drawn differently in Simplified Chinese and Japanese.
//! egui's system font discovery looks in the generic family first and appends
//! what it finds after the faces already installed, so a generic face that
//! happens to cover Han (DroidSansFallback on some Linux desktops) would draw
//! a Japanese UI with Chinese shapes, whatever locale it is given. The UI
//! language's own face (found by the core, `fonts::HanFaces`) is therefore
//! installed up front, which egui does before any discovery; the discovery
//! still covers every other script and symbol.
//!
//! The discovery is created once, when the Studio starts, with the system
//! locale: it enumerates the system fonts on a thread of its own, and a
//! language change must not start another. In Japanese and Chinese only the
//! characters the language's face lacks reach it; its locale still decides
//! Han shapes where there is no such face (the language picker of the other
//! catalogues, or a system without a face for the language).

use std::sync::Arc;

use omniphony_studio_core::fonts::{Face, FontBytes, HanFaces};

/// The Studio's fonts. The bundled and `--cjk-font` faces are installed
/// once; the language's face follows the UI language, and the discovery is
/// reinstalled behind it on each change.
pub struct Fonts {
    han: HanFaces,
    discovery: Arc<dyn egui::FontProvider>,
}

/// The name the `--cjk-font` face is installed under.
const EXPLICIT: &str = "cjk-fallback";

impl Fonts {
    /// Install egui's bundled faces and the `--cjk-font` face (already
    /// checked with `fonts::parses`), and start finding the system's fonts in
    /// the background. Called once, when the Studio starts.
    pub fn new(ctx: &egui::Context, explicit: Option<FontBytes>) -> Self {
        ctx.set_fonts(definitions(explicit));
        Self {
            han: HanFaces::spawn(),
            discovery: Arc::new(egui_system_font_provider::SystemFontProvider::new()),
        }
    }

    /// Follow the UI language `locale`, a catalogue id
    /// (`i18n::active_locale`). Call it at startup and whenever the language
    /// changes: egui rebuilds its fonts at the start of the next pass, so text
    /// on screen is redrawn with the new faces, and nothing discovered for the
    /// previous language stays in front.
    pub fn apply(&self, ctx: &egui::Context, locale: &str) {
        ctx.set_font_providers(providers(self.han.get(locale), Arc::clone(&self.discovery)));
    }
}

/// egui's defaults, then the explicit face at the end of both families.
fn definitions(explicit: Option<FontBytes>) -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(bytes) = explicit {
        fonts.font_data.insert(
            EXPLICIT.to_owned(),
            Arc::new(egui::FontData::from_blob(bytes, 0)),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push(EXPLICIT.to_owned());
        }
    }
    fonts
}

/// The language's face up front, then `discovery` for everything else.
fn providers(
    han: Option<Face>,
    discovery: Arc<dyn egui::FontProvider>,
) -> Vec<Arc<dyn egui::FontProvider>> {
    let mut providers: Vec<Arc<dyn egui::FontProvider>> = Vec::new();
    if let Some(face) = han {
        providers.push(Arc::new(LanguageFace(face)));
    }
    providers.push(discovery);
    providers
}

/// Installs one face up front in both text families.
struct LanguageFace(Face);

impl egui::FontProvider for LanguageFace {
    fn fonts_for_family(&self, family: &egui::FontFamily) -> Vec<egui::FontInsert> {
        if !matches!(
            family,
            egui::FontFamily::Proportional | egui::FontFamily::Monospace
        ) {
            return Vec::new();
        }
        vec![egui::FontInsert::new(
            &self.0.name,
            egui::FontData::from_blob(Arc::clone(&self.0.data), self.0.index),
            vec![egui::InsertFontFamily {
                family: family.clone(),
                priority: egui::FontPriority::Lowest,
            }],
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of egui's bundled faces under another name, standing in for a
    /// system face: CI has no CJK font, and the order is what is tested.
    fn face(name: &str, bundled: &str) -> Face {
        let bundled = &egui::FontDefinitions::default().font_data[bundled];
        Face {
            name: name.to_owned(),
            data: Arc::clone(&bundled.font),
            index: bundled.index,
        }
    }

    /// The faces egui draws `c` with, first the one it uses.
    fn drawn_with(ctx: &egui::Context, c: char) -> Vec<String> {
        let mut output = ctx.run_ui(Default::default(), |ui| {
            ui.label(c.to_string());
        });
        output.textures_delta.clear();
        ctx.fonts_mut(|fonts| {
            fonts
                .characters(&egui::FontFamily::Proportional)
                .get(&c)
                .cloned()
                .unwrap_or_default()
        })
    }

    /// The reported failure: a discovery that answers for the character with
    /// another face, as a generic family covering Han does, must not take
    /// it from the language's face; switching languages back and forth hands
    /// the character to each language's face in turn.
    #[test]
    fn the_languages_face_draws_the_character_across_language_changes() {
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let generic: Arc<dyn egui::FontProvider> =
            Arc::new(|request: &egui::FallbackRequest<'_>| {
                let bundled = &egui::FontDefinitions::default().font_data["Ubuntu-Light"];
                Some(egui::FontInsert::new(
                    "generic",
                    (**bundled).clone(),
                    vec![egui::InsertFontFamily {
                        family: request.family.clone(),
                        priority: egui::FontPriority::Lowest,
                    }],
                ))
            });
        // Both stand-ins lack 'Ə', which the generic face has: drawing it
        // first puts the generic face in the chain before 'A' is asked for,
        // as a desktop does with every character before the Han ones.
        let ja = || Some(face("ja-face", "Hack"));
        let zh = || Some(face("zh-face", "Hack"));
        for (han, expected) in [(ja(), "ja-face"), (zh(), "zh-face"), (ja(), "ja-face")] {
            ctx.set_font_providers(providers(han, Arc::clone(&generic)));
            assert_eq!(
                drawn_with(&ctx, 'Ə').first().map(String::as_str),
                Some("generic")
            );
            assert_eq!(
                drawn_with(&ctx, 'A').first().map(String::as_str),
                Some(expected)
            );
            // Nothing found for the previous language is left in the chain.
            let other = if expected == "ja-face" {
                "zh-face"
            } else {
                "ja-face"
            };
            assert!(!drawn_with(&ctx, 'A').iter().any(|name| name == other));
        }
        // Without a face for the language, the discovery answers.
        ctx.set_font_providers(providers(None, Arc::clone(&generic)));
        assert_eq!(
            drawn_with(&ctx, 'A').first().map(String::as_str),
            Some("generic")
        );
    }

    /// The `--cjk-font` face stays ahead of the language's face.
    #[test]
    fn the_explicit_face_comes_before_the_languages() {
        let ctx = egui::Context::default();
        let bundled = &egui::FontDefinitions::default().font_data["Hack"];
        let mut fonts = egui::FontDefinitions::empty();
        fonts
            .font_data
            .insert(EXPLICIT.to_owned(), Arc::clone(bundled));
        fonts
            .families
            .insert(egui::FontFamily::Proportional, vec![EXPLICIT.to_owned()]);
        fonts
            .families
            .insert(egui::FontFamily::Monospace, vec![EXPLICIT.to_owned()]);
        ctx.set_fonts(fonts);
        ctx.set_font_providers(providers(
            Some(face("ja-face", "Ubuntu-Light")),
            Arc::new(|_: &egui::FallbackRequest<'_>| None),
        ));
        assert_eq!(
            drawn_with(&ctx, 'A'),
            [EXPLICIT.to_owned(), "ja-face".to_owned()]
        );
        // And `definitions` appends it after egui's own faces.
        let defaults = egui::FontDefinitions::default();
        let with = definitions(Some(Arc::new(vec![0u8])));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            let mut expected = defaults.families[&family].clone();
            expected.push(EXPLICIT.to_owned());
            assert_eq!(with.families[&family], expected);
        }
        assert_eq!(definitions(None).families, defaults.families);
    }
}
