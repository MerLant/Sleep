use std::collections::BTreeSet;

use sleep_i18n::{DEFAULT_LOCALE, available, locale, messages_of, set_locale, t, t_for, tf_for};

fn placeholders(template: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let mut rest = template;
    while let Some((_, after)) = rest.split_once('{') {
        if let Some((name, tail)) = after.split_once('}') {
            set.insert(name.to_owned());
            rest = tail;
        } else {
            break;
        }
    }
    set
}

#[test]
fn all_builtin_locales_match_english_keys_and_placeholders() {
    let base = messages_of(DEFAULT_LOCALE).expect("en locale must exist");
    assert!(!base.is_empty());
    let locales = available();
    assert!(locales.len() >= 2, "expected en and ru locales");

    for info in locales {
        let pack = messages_of(&info.code).expect("registered locale must have messages");
        let missing: Vec<_> = base.keys().filter(|k| !pack.contains_key(*k)).collect();
        let extra: Vec<_> = pack.keys().filter(|k| !base.contains_key(*k)).collect();
        assert!(missing.is_empty(), "{} is missing keys: {missing:?}", info.code);
        assert!(extra.is_empty(), "{} has unknown keys: {extra:?}", info.code);
        for (key, en_val) in &base {
            let loc_val = &pack[key];
            assert_eq!(
                placeholders(en_val),
                placeholders(loc_val),
                "placeholder mismatch in {}.toml for key {key}",
                info.code
            );
        }
    }
}

#[test]
fn translates_and_interpolates() {
    assert_eq!(t_for("en", "settings.title"), "Settings");
    assert_eq!(t_for("ru", "settings.title"), "Настройки");
    assert_eq!(t_for("unknown", "settings.title"), "Settings");
    assert_eq!(t_for("en", "nonexistent.key"), "nonexistent.key");
    assert_eq!(tf_for("en", "chat.message_in", &[("channel", &"general")]), "Message in #general");
    assert_eq!(tf_for("ru", "chat.message_in", &[("channel", &"general")]), "Сообщение в «general»");
}

#[test]
fn switches_active_locale_and_normalizes_tags() {
    assert!(set_locale("ru_RU.UTF-8"));
    assert_eq!(locale(), "ru");
    assert_eq!(t("settings.title"), "Настройки");

    assert!(!set_locale("xx"));
    assert_eq!(locale(), "en");
    assert_eq!(t("settings.title"), "Settings");
}
