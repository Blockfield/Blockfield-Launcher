//! Launcher language: the startup choice, the live switch from `LangSwitch.pick`, saving it
//! and handing it to the game. Slint text follows `select_bundled_translation`; Rust-built
//! labels are applied again here.
use std::sync::Arc;

use launcher_app::LauncherAppState;
use launcher_core::i18n::{self, Lang};
use slint::ComponentHandle;
use tokio::runtime::Handle;

use crate::{AppWindow, LangSwitch, SiteLinks};

/// Harness runs (fixtures, goldens, e2e) stay Russian unless `BLOCKFIELD_UI_LANG` says
/// otherwise. A saved choice wins; players from before the setting keep Russian; a first
/// start follows the OS locale.
pub fn startup(harness: bool) -> Lang {
    if let Some(lang) = std::env::var("BLOCKFIELD_UI_LANG")
        .ok()
        .and_then(|value| Lang::parse(&value))
    {
        return lang;
    }
    if harness {
        return Lang::Ru;
    }
    let Ok(dir) = crate::runtime::app_data_dir() else {
        return Lang::Ru;
    };
    if !launcher_core::config::config_path(&dir).exists() {
        return Lang::from_locale(&sys_locale::get_locale().unwrap_or_default());
    }
    let mut config = launcher_core::config::load_config(&dir);
    if let Some(lang) = Lang::parse(&config.ui_lang) {
        return lang;
    }
    config.ui_lang = Lang::Ru.code().into();
    if let Err(error) = launcher_core::config::save_config(&dir, &config) {
        eprintln!("Cannot save the launcher language: {error}");
    }
    Lang::Ru
}

/// Russian is the .slint source text (empty bundle). `eng`/`ukr` are not locale names, so Slint
/// never auto-picks them from the OS locale: tests and goldens stay Russian everywhere.
fn slint_bundle(lang: Lang) -> &'static str {
    match lang {
        Lang::Ru => "",
        Lang::Uk => "ukr",
        Lang::En => "eng",
    }
}

/// Switches Slint and Rust text together. Call after the window exists.
pub fn apply(app: &AppWindow, lang: Lang) {
    i18n::set_current(lang);
    if let Err(error) = slint::select_bundled_translation(slint_bundle(lang)) {
        eprintln!("Cannot select the {} translation: {error:?}", lang.code());
    }
    app.global::<LangSwitch>().set_current(lang.code().into());
    crate::settings_tabs::apply_texts(app);
    crate::content::apply_language_texts(app);
    crate::backend::relabel_role(app);
}

/// blockfield.pro page in the launcher language; only the legal pages are linked.
pub fn site_url(page: &str) -> Option<String> {
    if page != "privacy" && page != "terms" {
        return None;
    }
    let prefix = match i18n::current() {
        Lang::Ru => "",
        Lang::Uk => "/uk",
        Lang::En => "/en",
    };
    Some(format!("https://blockfield.pro{prefix}/{page}"))
}

pub fn wire(app: &AppWindow, core: Option<(Arc<LauncherAppState>, Handle)>) {
    app.global::<SiteLinks>().on_open(|page| {
        let Some(url) = site_url(&page) else { return };
        if let Err(error) = launcher_app::status_ops::open_url(&url) {
            eprintln!("Cannot open {url}: {error}");
        }
    });
    let weak = app.as_weak();
    app.global::<LangSwitch>().on_pick(move |code| {
        let Some(app) = weak.upgrade() else { return };
        let Some(lang) = Lang::parse(&code) else {
            return;
        };
        let previous = i18n::current();
        if lang == previous {
            return;
        }
        apply(&app, lang);
        if let Some((state, handle)) = &core {
            let state = state.clone();
            let weak = app.as_weak();
            handle.spawn_blocking(move || {
                if save(&state, lang) {
                    return;
                }
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if i18n::current() == lang {
                        apply(&app, previous);
                    }
                });
            });
        }
    });
}

fn save(state: &LauncherAppState, lang: Lang) -> bool {
    match launcher_app::ops::settings::save_language(state, lang) {
        Ok(errors) => {
            for error in errors {
                eprintln!("Cannot save the game language: {error}");
            }
            true
        }
        Err(error) => {
            eprintln!("Cannot save the launcher language: {error}");
            false
        }
    }
}
