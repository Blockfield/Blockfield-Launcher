//! UI language for text the launcher builds in Rust. Slint markup is translated separately
//! (`@tr` + `native/app/lang/*.po`); both follow [`set_current`].
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Ru,
    Uk,
    En,
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

impl Lang {
    pub const ALL: [Lang; 3] = [Lang::Ru, Lang::Uk, Lang::En];

    /// Stored in `ui_lang` and used as the Slint translation folder (`en` = source text).
    pub fn code(self) -> &'static str {
        match self {
            Lang::Ru => "ru",
            Lang::Uk => "uk",
            Lang::En => "en",
        }
    }

    /// Minecraft `options.txt` language code.
    pub fn game_code(self) -> &'static str {
        match self {
            Lang::Ru => "ru_ru",
            Lang::Uk => "uk_ua",
            Lang::En => "en_us",
        }
    }

    /// `ru`, `ru_RU`, `uk-UA`, `en_us`… Unknown or empty is `None`.
    pub fn parse(value: &str) -> Option<Lang> {
        let value = value.trim().to_ascii_lowercase();
        let base = value.split(['-', '_', '.']).next().unwrap_or_default();
        match base {
            "ru" => Some(Lang::Ru),
            "uk" => Some(Lang::Uk),
            "en" => Some(Lang::En),
            _ => None,
        }
    }

    /// First-run choice from the OS locale; every other locale falls back to English.
    pub fn from_locale(locale: &str) -> Lang {
        Lang::parse(locale).unwrap_or(Lang::En)
    }
}

pub fn current() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::Uk,
        2 => Lang::En,
        _ => Lang::Ru,
    }
}

pub fn set_current(lang: Lang) {
    let value = match lang {
        Lang::Ru => 0,
        Lang::Uk => 1,
        Lang::En => 2,
    };
    CURRENT.store(value, Ordering::Relaxed);
}

/// Picks the Russian, Ukrainian or English variant for the current language. Only the chosen
/// expression is evaluated, so each can be a `format!`.
#[macro_export]
macro_rules! tr {
    ($ru:expr, $uk:expr, $en:expr $(,)?) => {
        match $crate::i18n::current() {
            $crate::i18n::Lang::Ru => $ru,
            $crate::i18n::Lang::Uk => $uk,
            $crate::i18n::Lang::En => $en,
        }
    };
}

#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    SERIAL
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locales_map_to_three_languages_with_english_fallback() {
        assert_eq!(Lang::parse("ru_RU.UTF-8"), Some(Lang::Ru));
        assert_eq!(Lang::parse("uk-UA"), Some(Lang::Uk));
        assert_eq!(Lang::parse("en_us"), Some(Lang::En));
        assert_eq!(Lang::parse(""), None);
        assert_eq!(Lang::from_locale("de-DE"), Lang::En);
        assert_eq!(Lang::from_locale("uk"), Lang::Uk);
        assert_eq!(Lang::Uk.game_code(), "uk_ua");
    }
}
