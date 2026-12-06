//! Launcher language switch, in its own process: the language is global, so other suites
//! stay on the Russian default while this one flips it.
use blockfield_native::{AppWindow, LangSwitch, fixtures, wire_app};
use i_slint_backend_testing::ElementHandle;
use launcher_core::i18n::{self, Lang};
use slint::ComponentHandle;

fn has_label(app: &AppWindow, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .is_some()
}

#[test]
fn picking_a_language_retranslates_slint_and_rust_text() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("test window");
    wire_app(&app, blockfield_native::backend::Backend::Fixtures).expect("wire test app");
    fixtures::apply_settings(&app).expect("settings fixtures");

    // Given the Russian default: Slint source text and Rust labels.
    assert!(has_label(&app, "ТОНКИЕ РУКИ"));
    assert_eq!(app.get_settings_title(), "НАСТРОЙКИ");

    // When the player picks English, both halves follow without a restart.
    app.global::<LangSwitch>().invoke_pick("en".into());
    assert_eq!(i18n::current(), Lang::En);
    assert_eq!(app.global::<LangSwitch>().get_current(), "en");
    assert!(has_label(&app, "SLIM ARMS"));
    assert!(!has_label(&app, "ТОНКИЕ РУКИ"));
    assert_eq!(app.get_settings_title(), "SETTINGS");

    // Ukrainian is a separate bundle, and Russian returns to the source text.
    app.global::<LangSwitch>().invoke_pick("uk".into());
    assert!(has_label(&app, "ТОНКІ РУКИ"));
    assert_eq!(app.get_settings_title(), "НАЛАШТУВАННЯ");
    assert_eq!(
        blockfield_native::lang::site_url("privacy").as_deref(),
        Some("https://blockfield.pro/uk/privacy")
    );
    assert_eq!(blockfield_native::lang::site_url("admin"), None);
    app.global::<LangSwitch>().invoke_pick("ru".into());
    assert!(has_label(&app, "ТОНКИЕ РУКИ"));
    assert_eq!(app.get_settings_title(), "НАСТРОЙКИ");
}
