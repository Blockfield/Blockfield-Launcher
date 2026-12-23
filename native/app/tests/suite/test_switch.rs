//! The header switch that sends both profiles to the test server.

use blockfield_native::{AppWindow, SettingsForm, backend::Backend, fixtures, wire_app};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::ComponentHandle;

fn switch(app: &AppWindow) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, "Тестовый сервер")
        .find(|element| element.accessible_role() == Some(AccessibleRole::Switch))
}

fn labels(app: &AppWindow, text: &str) -> usize {
    ElementHandle::find_by_accessible_label(app, text).count()
}

#[test]
fn only_the_team_sees_the_switch_and_it_marks_the_whole_window() {
    crate::init_slint();
    let app = AppWindow::new().unwrap();
    let (_host, _activity) = wire_app(&app, Backend::Fixtures).unwrap();
    fixtures::apply_main(&app, "main", "default").unwrap();
    app.show().unwrap();
    assert!(switch(&app).is_none(), "players must not see the switch");

    fixtures::apply_main(&app, "main", "builder").unwrap();
    let element = switch(&app).expect("team sees the switch");
    assert_eq!(element.accessible_checked(), Some(false));
    element.invoke_accessible_default_action();
    assert!(app.get_test_server());
    assert!(app.global::<SettingsForm>().get_data().test);
    assert_eq!(switch(&app).unwrap().accessible_checked(), Some(true));
    assert!(!app.get_workshop(), "the switch keeps the chosen profile");

    let mut data = app.get_main_data();
    data.checked = false;
    data.test_off = true;
    data.check_error = "TEST_SERVER_OFF: 404".into();
    app.set_main_data(data);
    assert!(labels(&app, "ВЫКЛЮЧЕН") > 0, "the button names the state");
    assert!(
        labels(
            &app,
            "Тестовый сервер выключен. Лаунчер сам заметит, когда его включат."
        ) > 0
    );
}
