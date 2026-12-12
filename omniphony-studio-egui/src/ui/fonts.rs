//! Where glyphs come from: egui's bundled faces first, then the system's own
//! font fallback, asked in the Studio's language rather than the system's.
//!
//! Han characters are drawn differently in Simplified Chinese, Traditional
//! Chinese and Japanese, and the system fallback picks its Han face by locale.
//! eframe's own provider asks in the system locale, so a French desktop with
//! the Studio in Chinese would draw the Chinese labels with whatever face the
//! system ranks first for Han, often the Japanese one. Asking in the UI
//! language picks the face that matches the text.

use std::sync::Arc;

/// Point the system font fallback at `locale`, a catalogue id such as
/// `zh-CN` or `ja` (`i18n::active_locale`). Call it whenever the language
/// changes: egui rebuilds its fonts at the start of the next pass, so text
/// already on screen is redrawn with the new faces.
pub fn follow_locale(ctx: &egui::Context, locale: &str) {
    ctx.set_font_providers(vec![Arc::new(
        egui_system_font_provider::SystemFontProvider::new().with_locale(Some(locale)),
    )]);
}
