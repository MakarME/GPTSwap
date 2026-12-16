use raven::{Rlocale_load_csv_from_memory, Rlocale_set_language};
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    System,
    English,
    Russian,
}

static RUSSIAN: AtomicBool = AtomicBool::new(false);
const STRINGS: &str = include_str!("locale.csv");

pub fn is_russian() -> bool {
    RUSSIAN.load(Ordering::Relaxed)
}

pub fn tr<T>(en: T, ru: T) -> T {
    if is_russian() { ru } else { en }
}

macro_rules! local_format {
    ($en:literal, $ru:literal $(, $argument:expr)* $(,)?) => {
        if $crate::i18n::is_russian() {
            format!($ru $(, $argument)*)
        } else {
            format!($en $(, $argument)*)
        }
    };
}
pub(crate) use local_format;

fn use_russian(language: Language, system: u16) -> bool {
    match language {
        Language::System => system & 0x3ff == 0x19,
        Language::Russian => true,
        Language::English => false,
    }
}

pub fn set(language: Language) {
    let system = unsafe { GetUserDefaultUILanguage() };
    let russian = use_russian(language, system);
    RUSSIAN.store(russian, Ordering::Relaxed);
    unsafe { Rlocale_set_language(if russian { c"ru" } else { c"en" }.as_ptr()) };
}

pub fn init(language: Language) {
    unsafe { Rlocale_load_csv_from_memory(STRINGS.as_ptr().cast(), STRINGS.len()) };
    set(language);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_system_until_an_explicit_language_is_chosen() {
        assert!(use_russian(Language::System, 0x0419));
        assert!(!use_russian(Language::System, 0x0409));
        assert!(!use_russian(Language::System, 0x0422));
        assert!(!use_russian(Language::English, 0x0419));
        assert!(use_russian(Language::Russian, 0x0409));
    }
}
