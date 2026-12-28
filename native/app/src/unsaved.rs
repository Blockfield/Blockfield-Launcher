//! Guard for actions that would lose or ignore unsaved settings edits.
use std::cell::{Cell, RefCell};

use slint::ComponentHandle;

use crate::{AppWindow, SettingsForm};

const LOGOUT: &str = "logout";
const CLOSE: &str = "close";
const DEPLOY: &str = "deploy";
const UPDATE_LAUNCH: &str = "update-launch";
const LAUNCHER_RESTART: &str = "launcher-restart";
const JOIN: &str = "join:";
const SETTINGS_SCREEN: i32 = 3;

thread_local! {
    static RUN_AFTER_SAVE: Cell<bool> = const { Cell::new(false) };
    static RUN_AFTER_CHECK: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn defer(app: &AppWindow, action: &str) -> bool {
    if !app.get_show_main() || !app.global::<SettingsForm>().get_dirty() {
        return false;
    }
    RUN_AFTER_SAVE.set(false);
    app.set_unsaved_action(action.into());
    true
}

pub(crate) fn defer_logout(app: &AppWindow) -> bool {
    defer(app, LOGOUT)
}

pub(crate) fn defer_close(app: &AppWindow) -> bool {
    defer(app, CLOSE)
}

pub(crate) fn defer_deploy(app: &AppWindow) -> bool {
    defer(app, DEPLOY)
}

pub(crate) fn defer_update_launch(app: &AppWindow) -> bool {
    defer(app, UPDATE_LAUNCH)
}

pub(crate) fn defer_launcher_restart(app: &AppWindow) -> bool {
    defer(app, LAUNCHER_RESTART)
}

pub(crate) fn defer_join(app: &AppWindow, id: &str) -> bool {
    defer(app, &format!("{JOIN}{id}"))
}

pub(crate) fn wire(app: &AppWindow) {
    let weak = app.as_weak();
    app.on_unsaved_choice(move |choice| {
        let Some(app) = weak.upgrade() else { return };
        let form = app.global::<SettingsForm>();
        if form.get_saving() {
            return;
        }
        match choice.as_str() {
            "save" => {
                RUN_AFTER_SAVE.set(true);
                form.invoke_save();
                if !form.get_saving() && form.get_dirty() {
                    save_failed(&app);
                }
            }
            "discard" => {
                let action = take(&app);
                form.set_dirty(false);
                form.invoke_reset();
                run(&app, &action);
            }
            _ => {
                take(&app);
            }
        }
    });
}

fn take(app: &AppWindow) -> String {
    RUN_AFTER_SAVE.set(false);
    let action = app.get_unsaved_action().to_string();
    app.set_unsaved_action("".into());
    action
}

/// Settings reached the disk: continue the action that opened the dialog.
pub(crate) fn save_succeeded(app: &AppWindow) {
    if !RUN_AFTER_SAVE.get() {
        return;
    }
    let action = take(app);
    let starts_game = action == DEPLOY || action.starts_with(JOIN);
    if starts_game && app.get_main_data().checking {
        RUN_AFTER_CHECK.set(Some(action));
    } else {
        run(app, &action);
    }
}

/// Saving failed: drop the action and show the settings error.
pub(crate) fn save_failed(app: &AppWindow) {
    if !RUN_AFTER_SAVE.get() {
        return;
    }
    take(app);
    app.invoke_navigate(SETTINGS_SCREEN);
}

/// A foreground pack check ended: start the game launch that waited for it.
pub(crate) fn check_finished(app: &AppWindow) {
    let Some(action) = RUN_AFTER_CHECK.take() else {
        return;
    };
    if app.get_main_data().check_error.is_empty() {
        run(app, &action);
    }
}

pub(crate) fn forget_waiting_launch() {
    RUN_AFTER_CHECK.set(None);
}

fn run(app: &AppWindow, action: &str) {
    match action {
        LOGOUT => app.global::<SettingsForm>().invoke_logout(),
        CLOSE => app.invoke_request_close(),
        DEPLOY => app.invoke_deploy(),
        UPDATE_LAUNCH => app.invoke_update_launch(),
        LAUNCHER_RESTART => app.invoke_launcher_restart(),
        _ => {
            if let Some(id) = action.strip_prefix(JOIN) {
                app.invoke_join(id.into());
            }
        }
    }
}
