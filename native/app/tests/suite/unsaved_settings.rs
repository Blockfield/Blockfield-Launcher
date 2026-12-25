use blockfield_native::{AppWindow, SettingsForm, backend::Backend, fixtures, wire_app};
use i_slint_backend_testing::ElementHandle;
use slint::ComponentHandle;

const QUESTION: &str = "Сохранить изменения в настройках?";

fn app_with_edits(java_path: &str) -> AppWindow {
    crate::init_slint();
    let app = AppWindow::new().unwrap();
    wire_app(&app, Backend::Fixtures).unwrap();
    fixtures::apply_main(&app, "main", "default").unwrap();
    app.show().unwrap();
    let form = app.global::<SettingsForm>();
    let mut data = form.get_data();
    data.force_tcp = true;
    data.java_path = java_path.into();
    form.set_data(data);
    form.invoke_edited();
    app
}

fn asks(app: &AppWindow) -> bool {
    ElementHandle::find_by_accessible_label(app, QUESTION)
        .next()
        .is_some()
}

fn press(app: &AppWindow, label: &str) {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|element| {
            element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
        })
        .unwrap_or_else(|| panic!("button {label}"))
        .invoke_accessible_default_action();
}

fn started(app: &AppWindow) -> bool {
    app.get_main_data().launching
}

#[test]
fn saving_continues_the_launch() {
    let app = app_with_edits("");
    app.invoke_deploy();
    assert!(asks(&app));
    assert!(!started(&app));
    app.invoke_unsaved_choice("save".into());
    assert!(!asks(&app));
    assert!(!app.global::<SettingsForm>().get_dirty());
    assert!(app.global::<SettingsForm>().get_data().force_tcp);
    assert!(started(&app));
}

#[test]
fn discarding_restores_the_saved_settings_and_continues() {
    let app = app_with_edits("");
    app.invoke_deploy();
    press(&app, "НЕ СОХРАНЯТЬ");
    assert!(!asks(&app));
    assert!(!app.global::<SettingsForm>().get_dirty());
    assert!(!app.global::<SettingsForm>().get_data().force_tcp);
    assert!(started(&app));
}

#[test]
fn cancelling_keeps_the_edits_and_stops_the_action() {
    let app = app_with_edits("");
    app.invoke_deploy();
    press(&app, "ОТМЕНА");
    assert!(!asks(&app));
    assert!(app.global::<SettingsForm>().get_dirty());
    assert!(!started(&app));
}

#[test]
fn a_failed_save_opens_settings_with_the_error() {
    let app = app_with_edits("/missing/java");
    app.invoke_deploy();
    app.invoke_unsaved_choice("save".into());
    assert!(!asks(&app));
    assert_eq!(app.get_active(), 3);
    assert!(!app.global::<SettingsForm>().get_error().is_empty());
    assert!(!started(&app));
}

#[test]
fn logout_and_closing_ask_first() {
    let app = app_with_edits("");
    app.global::<SettingsForm>().invoke_logout();
    assert!(asks(&app));
    assert!(app.get_show_main());
    app.invoke_unsaved_choice("cancel".into());
    app.invoke_request_close();
    assert!(asks(&app));
    app.invoke_unsaved_choice("cancel".into());
    app.window()
        .dispatch_event(slint::platform::WindowEvent::CloseRequested);
    assert!(asks(&app));
    assert!(app.window().is_visible());
}

#[test]
fn a_clean_form_never_asks() {
    let app = app_with_edits("");
    app.global::<SettingsForm>().invoke_reset();
    app.invoke_deploy();
    assert!(!asks(&app));
    assert!(started(&app));
}
