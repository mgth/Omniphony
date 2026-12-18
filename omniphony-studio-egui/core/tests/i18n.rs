//! Exercise the process-wide locale in a separate test binary.
use omniphony_studio_core::i18n::{active_locale, lookup, set_locale, t, tf};

#[test]
fn language_changes_preserve_dynamic_keys_and_literal_device_names() {
    let key = String::from("common.cancel");
    for (preference, locale, cancel) in [
        ("ja", "ja", "キャンセル"),
        ("zh-CN", "zh-CN", "取消"),
        ("pt-BR", "pt-BR", "Cancelar"),
        ("pt-PT", "en", "Cancel"),
        ("fr", "fr", "Annuler"),
        ("zh-TW", "en", "Cancel"),
    ] {
        set_locale(preference);
        assert_eq!(active_locale(), locale);
        assert_eq!(lookup(&key), Some(cancel));
        let label: &'static str = t(&key);
        assert_eq!(label, cancel);
        assert_eq!(
            tf(
                "audio.summary",
                &[
                    ("device", "USB {rate}"),
                    ("rate", "48 kHz"),
                    ("format", "F32"),
                ],
            ),
            "USB {rate} • 48 kHz • F32"
        );
    }
}
