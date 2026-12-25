//! Remote CMS `content.json` loader and Tauri-parity fallback defaults.
//! Mirrors `src/lib/content.ts`, `src/lib/api-base.ts`, and `src/app/constants.ts`.
use std::sync::{OnceLock, RwLock};

use serde_json::Value;
use slint::{ModelRc, SharedString, VecModel, Weak};
use tokio::runtime::Handle;

use crate::{AppWindow, MainFeature};
use launcher_core::tr;

/// Content language: the launcher language picked by the player.
pub fn lang() -> &'static str {
    launcher_core::i18n::current().code()
}

const DEFAULT_CHROME_TITLE: &str = "BLOCKFIELD LAUNCHER";
const DEFAULT_SEASON: &str = "Minecraft 1.21.1 · Fabric";

fn default_brand_subtitle() -> &'static str {
    tr!("КОМАНДНЫЕ МАТЧИ", "КОМАНДНІ МАТЧІ", "TEAM MATCHES")
}
fn default_support_label() -> &'static str {
    tr!("ПОДДЕРЖКА", "ПІДТРИМКА", "SUPPORT")
}
pub fn default_network_label() -> &'static str {
    tr!(
        "АККАУНТ BLOCKFIELD",
        "АКАУНТ BLOCKFIELD",
        "BLOCKFIELD ACCOUNT"
    )
}
fn default_description() -> &'static str {
    tr!(
        "Командные матчи с захватом точек. Выбирай класс и снаряжение, занимай позиции и сохраняй билеты своей команды.",
        "Командні матчі із захопленням точок. Обирай клас і спорядження, займай позиції й зберігай квитки своєї команди.",
        "Team matches with capture points. Pick a class and loadout, take positions and keep your team's tickets."
    )
}
fn default_server_name() -> &'static str {
    tr!(
        "BLOCKFIELD · ОСНОВНОЙ",
        "BLOCKFIELD · ОСНОВНИЙ",
        "BLOCKFIELD · MAIN"
    )
}
fn default_update_description() -> &'static str {
    tr!(
        "Лаунчер скачает обновления и проверит файлы игры. Дождись завершения перед запуском.",
        "Лаунчер завантажить оновлення й перевірить файли гри. Дочекайся завершення перед запуском.",
        "The launcher downloads updates and verifies the game files. Wait for it to finish before launching."
    )
}
fn default_settings_preferences() -> &'static str {
    tr!(
        "ПАРАМЕТРЫ ЛАУНЧЕРА",
        "ПАРАМЕТРИ ЛАУНЧЕРА",
        "LAUNCHER PREFERENCES"
    )
}

pub fn nav_labels() -> [&'static str; 4] {
    tr!(
        ["ИГРАТЬ", "ОБНОВЛЕНИЯ", "ТОП", "НАСТРОЙКИ"],
        ["ГРАТИ", "ОНОВЛЕННЯ", "ТОП", "НАЛАШТУВАННЯ"],
        ["PLAY", "UPDATES", "TOP", "SETTINGS"]
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedContent {
    pub chrome_title: String,
    pub brand: String,
    pub brand_subtitle: String,
    pub support_label: String,
    pub server_ip: String,
    pub operation_name: String,
    pub season: String,
    pub description: String,
    pub server_name: String,
    pub update_description: String,
    pub settings_preferences: String,
    pub features: Vec<MainFeature>,
}

fn cache() -> &'static RwLock<Option<ResolvedContent>> {
    static CACHE: OnceLock<RwLock<Option<ResolvedContent>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

pub fn reset_cache() {
    *cache().write().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn cached() -> Option<ResolvedContent> {
    cache().read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn default_server_ip() -> String {
    std::env::var("VITE_SERVER_IP")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            option_env!("VITE_SERVER_IP")
                .filter(|v| !v.trim().is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "play.blockfield.pro".to_owned())
}

pub fn default_brand() -> String {
    std::env::var("VITE_BRAND")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            option_env!("VITE_BRAND")
                .filter(|v| !v.trim().is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "BLOCKFIELD".to_owned())
}

pub fn launcher_version_label() -> String {
    tr!(
        format!("ЛАУНЧЕР v{}", env!("CARGO_PKG_VERSION")),
        format!("ЛАУНЧЕР v{}", env!("CARGO_PKG_VERSION")),
        format!("LAUNCHER v{}", env!("CARGO_PKG_VERSION"))
    )
}

/// `contentText` (`src/lib/content.ts:26-31`): first non-whitespace string at `keys`.
pub fn content_text<'a>(content: Option<&'a Value>, keys: &[&str]) -> Option<&'a str> {
    let obj = content?.as_object()?;
    for key in keys {
        if let Some(value) = obj.get(*key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value);
        }
    }
    None
}

/// `localizedContentText` (`src/lib/content.ts:33-54`): `{ ...en, ...lang }[translation_key]` -> top-level keys.
pub fn localized_content_text<'a>(
    content: Option<&'a Value>,
    lang: &str,
    translation_key: &str,
    keys: &[&str],
) -> Option<&'a str> {
    let translated = content
        .and_then(|c| c.get("translations"))
        .and_then(|translations| {
            let localized = translations.get(lang).and_then(Value::as_object);
            let english = translations.get("en").and_then(Value::as_object);
            localized
                .and_then(|table| table.get(translation_key))
                .or_else(|| english.and_then(|table| table.get(translation_key)))
        })
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    translated.or_else(|| content_text(content, keys))
}

pub fn default_features() -> Vec<MainFeature> {
    let items: [(&str, &str, &str); 4] = tr!(
        [
            (
                "flag",
                "ЗАХВАТ ТОЧЕК",
                "Удерживай точки и сохраняй билеты своей команды."
            ),
            (
                "swords",
                "КЛАССЫ",
                "Штурмовик и марксман. Инженер, снайпер и оператор FPV зависят от настроек матча и числа игроков."
            ),
            (
                "crosshair",
                "СНАРЯЖЕНИЕ",
                "Выбери комплект оружия, доступный твоему классу."
            ),
            (
                "gamepad-2",
                "ИГРОВОЕ МЕНЮ",
                "Режим, класс и точку высадки выбирай на планшете в игре."
            ),
        ],
        [
            (
                "flag",
                "ЗАХОПЛЕННЯ ТОЧОК",
                "Утримуй точки й зберігай квитки своєї команди."
            ),
            (
                "swords",
                "КЛАСИ",
                "Штурмовик і марксман. Інженер, снайпер і оператор FPV залежать від налаштувань матчу та кількості гравців."
            ),
            (
                "crosshair",
                "СПОРЯДЖЕННЯ",
                "Обери комплект зброї, доступний твоєму класу."
            ),
            (
                "gamepad-2",
                "ІГРОВЕ МЕНЮ",
                "Режим, клас і точку висадки обирай на планшеті в грі."
            ),
        ],
        [
            (
                "flag",
                "CAPTURE POINTS",
                "Hold control points and keep your team's tickets."
            ),
            (
                "swords",
                "CLASSES",
                "Assault and marksman. Engineer, sniper and FPV operator depend on match settings and player count."
            ),
            (
                "crosshair",
                "LOADOUT",
                "Pick a weapon kit available to your class."
            ),
            (
                "gamepad-2",
                "GAME MENU",
                "Pick the mode, class and drop point on the in-game tablet."
            ),
        ]
    );
    items
        .into_iter()
        .map(|(icon, title, description)| MainFeature {
            icon: icon.into(),
            title: title.into(),
            description: description.into(),
        })
        .collect()
}

pub fn resolve_features(content: Option<&Value>, lang: &str) -> Vec<MainFeature> {
    let Some(items) = content
        .and_then(|c| c.get("features"))
        .and_then(Value::as_array)
    else {
        return default_features();
    };
    let mut resolved = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(raw_title) = item
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(raw_desc) = item
            .get("desc")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let title_key = format!("feature.{index}.title");
        let desc_key = format!("feature.{index}.desc");
        let title = localized_content_text(content, lang, &title_key, &[]).unwrap_or(raw_title);
        let desc = localized_content_text(content, lang, &desc_key, &[]).unwrap_or(raw_desc);
        let icon = match item.get("icon").and_then(Value::as_str) {
            Some("swords") => "swords",
            Some("truck") => "truck",
            Some("crosshair") => "crosshair",
            Some("gamepad-2") => "gamepad-2",
            _ => "flag",
        };
        resolved.push(MainFeature {
            icon: icon.into(),
            title: title.into(),
            description: desc.into(),
        });
    }
    if resolved.is_empty() {
        default_features()
    } else {
        resolved
    }
}

pub fn resolve(content: Option<&Value>, lang: &str) -> ResolvedContent {
    let brand_fallback = default_brand();
    let server_ip_fallback = default_server_ip();
    ResolvedContent {
        chrome_title: localized_content_text(
            content,
            lang,
            "content.chromeTitle",
            &["chromeTitle", "chrome_title"],
        )
        .unwrap_or(DEFAULT_CHROME_TITLE)
        .to_owned(),
        brand: content_text(content, &["brand"])
            .unwrap_or(&brand_fallback)
            .to_owned(),
        brand_subtitle: localized_content_text(
            content,
            lang,
            "content.brandSubtitle",
            &["brandSubtitle", "brand_subtitle"],
        )
        .unwrap_or(default_brand_subtitle())
        .to_owned(),
        support_label: localized_content_text(
            content,
            lang,
            "content.supportLabel",
            &["supportLabel", "support_label"],
        )
        .unwrap_or(default_support_label())
        .to_owned(),
        server_ip: content_text(content, &["serverIp", "server_ip"])
            .unwrap_or(&server_ip_fallback)
            .to_owned(),
        operation_name: localized_content_text(
            content,
            lang,
            "content.operationName",
            &["operationName", "operation_name"],
        )
        .unwrap_or(&brand_fallback)
        .to_owned(),
        season: localized_content_text(content, lang, "content.season", &["season"])
            .unwrap_or(DEFAULT_SEASON)
            .to_owned(),
        description: localized_content_text(content, lang, "content.description", &["description"])
            .unwrap_or(default_description())
            .to_owned(),
        server_name: localized_content_text(
            content,
            lang,
            "content.serverName",
            &["serverName", "server_name"],
        )
        .unwrap_or(default_server_name())
        .to_owned(),
        update_description: localized_content_text(
            content,
            lang,
            "content.updateDescription",
            &["updateDescription", "update_description"],
        )
        .unwrap_or(default_update_description())
        .to_owned(),
        settings_preferences: localized_content_text(
            content,
            lang,
            "content.settingsPreferences",
            &["settingsPreferences", "settings_preferences"],
        )
        .unwrap_or(default_settings_preferences())
        .to_owned(),
        features: resolve_features(content, lang),
    }
}

/// Apply Tauri-identical non-fixture defaults for real `Backend::Core` runs.
pub fn apply_shell_defaults(app: &AppWindow) {
    app.set_username("—".into());
    app.set_role(crate::backend::role_label(None).into());
    app.set_update_data(crate::update::default_data());
    app.set_launcher_update_data(crate::update::default_launcher_data());
    apply_language_texts(app);
}

/// Shell labels and server content that depend on the launcher language; runs again on switch.
pub fn apply_language_texts(app: &AppWindow) {
    app.set_launcher_label(launcher_version_label().into());
    app.set_network_label(default_network_label().into());
    app.set_nav_labels(ModelRc::new(VecModel::from(
        nav_labels().map(SharedString::from).to_vec(),
    )));
    let raw = raw_cache()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let resolved = resolve(raw.as_ref(), lang());
    if raw.is_some() {
        *cache().write().unwrap_or_else(|e| e.into_inner()) = Some(resolved.clone());
    }
    apply_resolved(app, &resolved);
}

pub fn apply_cached_or_default(app: &AppWindow) {
    let resolved = cached().unwrap_or_else(|| resolve(None, lang()));
    apply_resolved(app, &resolved);
}

/// Last fetched content JSON, kept so a language switch re-resolves it without a refetch.
fn raw_cache() -> &'static RwLock<Option<Value>> {
    static RAW: OnceLock<RwLock<Option<Value>>> = OnceLock::new();
    RAW.get_or_init(|| RwLock::new(None))
}

pub fn apply_resolved(app: &AppWindow, resolved: &ResolvedContent) {
    app.set_chrome_title(resolved.chrome_title.as_str().into());
    app.set_brand(resolved.brand.as_str().into());
    app.set_subtitle(resolved.brand_subtitle.as_str().into());
    app.set_support_label(resolved.support_label.as_str().into());
    app.set_settings_subtitle(
        resolved
            .settings_preferences
            .trim_start_matches(['/', ' '])
            .into(),
    );
    let mut main = app.get_main_data();
    main.operation_name = resolved.operation_name.as_str().into();
    main.season = resolved.season.as_str().into();
    main.description = resolved.description.as_str().into();
    main.server_name = resolved.server_name.as_str().into();
    main.server_ip_fallback = resolved.server_ip.as_str().into();
    app.set_main_data(main);
    app.set_main_features(ModelRc::new(VecModel::from(resolved.features.clone())));
    let mut update = app.get_update_data();
    update.operation = resolved.operation_name.as_str().into();
    update.description = resolved.update_description.as_str().into();
    app.set_update_data(update);
    crate::backend::sync_footer_server_label(app);
}

/// Base URL matching `src/lib/api-base.ts`: `VITE_BLOCKFIELD_PACK_URL`, or `https://blockfield.pro` in debug builds.
pub fn content_base_url() -> Option<String> {
    launcher_app::ops::pack_check::pack_base_url()
        .ok()
        .or_else(|| cfg!(debug_assertions).then(|| "https://blockfield.pro".to_owned()))
}

pub async fn fetch_from_base(base: &str) -> Option<Value> {
    launcher_app::status_ops::launcher_content(base).await
}

/// Fetch remote `content.json` once at startup and overlay all UI strings.
pub fn spawn_fetch(weak: Weak<AppWindow>, handle: &Handle) {
    let Some(base) = content_base_url() else {
        return;
    };
    handle.spawn(async move {
        let Some(raw) = fetch_from_base(&base).await else {
            return;
        };
        let resolved = resolve(Some(&raw), lang());
        *raw_cache().write().unwrap_or_else(|e| e.into_inner()) = Some(raw);
        *cache().write().unwrap_or_else(|e| e.into_inner()) = Some(resolved.clone());
        let _ = weak.upgrade_in_event_loop(move |app| {
            apply_resolved(&app, &resolved);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn localized_content_text_prefers_lang_then_en_then_top_level() {
        let content = json!({
            "operation_name": "TOP_OP",
            "description": "   ",
            "serverName": "TOP_SERVER",
            "season": "TOP_SEASON",
            "translations": {
                "en": {
                    "content.operationName": "EN_OP",
                    "content.serverName": "EN_SERVER",
                    "content.season": "EN_SEASON",
                    "content.description": "   "
                },
                "ru": {
                    "content.operationName": "RU_OP",
                    "content.serverName": " "
                }
            }
        });
        assert_eq!(
            localized_content_text(
                Some(&content),
                "ru",
                "content.operationName",
                &["operationName", "operation_name"]
            ),
            Some("RU_OP")
        );
        // Matches Tauri `{ ...en, ...ru }`: blank ru key shadows en and falls back to top-level.
        assert_eq!(
            localized_content_text(
                Some(&content),
                "ru",
                "content.serverName",
                &["serverName", "server_name"]
            ),
            Some("TOP_SERVER")
        );
        // Missing ru key falls back to en before top-level.
        assert_eq!(
            localized_content_text(Some(&content), "ru", "content.season", &["season"]),
            Some("EN_SEASON")
        );
        // Blank everywhere returns None.
        assert_eq!(
            localized_content_text(
                Some(&content),
                "ru",
                "content.description",
                &["description"]
            ),
            None
        );
    }

    #[test]
    fn resolve_applies_live_cms_fields_and_features() {
        let live = json!({
            "brand": "BLOCKFIELD",
            "serverName": "BLOCKFIELD",
            "serverIp": "play.blockfield.pro:25565",
            "updateDescription": "Лаунчер проверяет файлы сборки и скачивает необходимые обновления.",
            "features": [
                { "icon": "flag", "title": "ЗАХВАТ ТОЧЕК", "desc": "Desc 1" },
                { "icon": "unknown", "title": "BAD_ICON", "desc": "Desc 2" },
                { "icon": "swords", "title": "", "desc": "Skipped empty title" },
                { "icon": "gamepad-2", "title": "ИГРОВОЕ МЕНЮ", "desc": "Выбирайте комнату, класс и точку появления через меню в игре." }
            ],
            "translations": {
                "ru": {
                    "feature.3.title": "МЕНЮ В ИГРЕ"
                }
            }
        });
        let resolved = resolve(Some(&live), "ru");
        assert_eq!(resolved.server_name, "BLOCKFIELD");
        assert_eq!(resolved.server_ip, "play.blockfield.pro:25565");
        assert_eq!(
            resolved.update_description,
            "Лаунчер проверяет файлы сборки и скачивает необходимые обновления."
        );
        assert_eq!(resolved.features.len(), 3);
        assert_eq!(resolved.features[1].icon, "flag");
        assert_eq!(resolved.features[2].icon, "gamepad-2");
        assert_eq!(resolved.features[2].title, "МЕНЮ В ИГРЕ");
        assert_eq!(
            resolved.features[2].description,
            "Выбирайте комнату, класс и точку появления через меню в игре."
        );
    }

    #[test]
    fn resolve_empty_features_falls_back_to_four_defaults() {
        let resolved = resolve(Some(&json!({"features": []})), "ru");
        assert_eq!(resolved.features.len(), 4);
        assert_eq!(resolved.features[3].icon, "gamepad-2");
    }
}
