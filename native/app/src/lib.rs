pub mod auth;
pub mod avatars;
pub mod backend;
pub mod bridge;
pub mod capture;
pub mod content;
pub mod deep_link;
pub mod e2e;
pub mod fixtures;
pub mod idle_self_check;
pub mod lang;
mod main_e2e;
pub mod main_ops;
pub mod motion;
pub mod pickers;
pub mod runtime;
pub mod settings_e2e;
pub mod settings_fixtures;
pub mod settings_tabs;
pub mod single_instance;
pub mod skin;
pub mod skin_upload;
pub mod stats;
mod transfer;
mod units;
mod unsaved;
pub mod update;
pub mod window_activity;
pub mod window_fit;

pub use blockfield_ui::*;
pub use skin3d::slint::PreviewHost;

use std::rc::Rc;

use launcher_app::status_ops;
use launcher_core::tr;
use slint::ComponentHandle;

/// Wayland `xdg_toplevel.app_id` and X11 `WM_CLASS` matching the packaged
/// `.desktop` `StartupWMClass` so desktop docks/taskbars resolve the launcher's
/// icon and name.
pub fn xdg_app_id(dev: bool) -> &'static str {
    if dev {
        "blockfield-launcher-dev"
    } else {
        "blockfield-launcher"
    }
}

/// Support link target, mirroring `DISCORD_URL` in src/app/constants.ts:
/// a runtime override wins, then the build-time Vite value, then the invite
/// fallback. Runtime first follows the `pack_base_url` precedent so tests
/// and dev shells can point elsewhere without rebuilding.
pub fn support_url() -> String {
    std::env::var("VITE_DISCORD_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .or_else(|| option_env!("VITE_DISCORD_URL").map(str::to_string))
        .unwrap_or_else(|| "https://discord.gg/cAUcpeCVDM".to_owned())
}

/// Default maintenance labels (RU/UK/EN) used when the server omits a custom message.
pub(crate) const DEFAULT_MAINTENANCE: [&str; 3] = [
    "Идут технические работы",
    "Тривають технічні роботи",
    "Maintenance in progress",
];

/// Room maintenance banner (Tauri `RoomList.tsx` parity): avoids double-printing
/// the default maintenance label when `backend.rs` supplies the empty-message sentinel,
/// and avoids `".."` when custom text already ends with sentence punctuation.
pub fn maintenance_banner(maintenance: slint::SharedString) -> slint::SharedString {
    let trimmed = maintenance.trim();
    if trimmed.is_empty() || DEFAULT_MAINTENANCE.contains(&trimmed) {
        return tr!(
            "Идут технические работы. Матчи откроются после их завершения.",
            "Тривають технічні роботи. Матчі відкриються після їх завершення.",
            "Maintenance in progress. Matches open once it is over."
        )
        .into();
    }
    // Intentional Tauri deviation: RoomList.tsx renders `${maintenance}` verbatim,
    // we add the missing terminal period for a full sentence.
    let sep = if trimmed.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    tr!(
        format!("Идут технические работы: {trimmed}{sep} Матчи откроются после их завершения."),
        format!("Тривають технічні роботи: {trimmed}{sep} Матчі відкриються після їх завершення."),
        format!("Maintenance in progress: {trimmed}{sep} Matches open once it is over.")
    )
    .into()
}

/// Tauri `CloseRequested` parity (src-tauri/src/lib.rs): while the game is
/// busy the window hides instead of quitting; the launch exit thread always
/// runs `restore` (core ops::launch), so the window comes back on game exit.
/// `main-data.phase` mirrors `GameState` through the bridge; `launching`
/// covers the click-to-event gap before the first status arrives.
pub fn hide_instead_of_quit(app: &AppWindow) -> bool {
    let data = app.get_main_data();
    // The update screen launches on its own (update_data.launching) before any
    // main-screen status arrives, so both screens count as busy.
    if data.phase == "idle" && !data.launching && !app.get_update_data().launching {
        return false;
    }
    let _ = app.hide();
    true
}

/// Build the app window and wire every callback exactly as the shipped binary
/// does, so headless integration tests drive the real UI tree (same code path
/// as production; only the backend and the event loop differ).
pub fn wire_app(
    app: &AppWindow,
    backend: backend::Backend,
) -> std::io::Result<(Rc<PreviewHost>, Rc<window_activity::Activity>)> {
    let weak = app.as_weak();
    app.on_minimize(move || {
        if let Some(app) = weak.upgrade() {
            app.window().set_minimized(true);
        }
    });
    let weak = app.as_weak();
    app.on_maximize(move || {
        if let Some(app) = weak.upgrade() {
            app.window().set_maximized(!app.window().is_maximized());
        }
    });
    let weak = app.as_weak();
    app.on_request_close(move || {
        if let Some(app) = weak.upgrade()
            && (hide_instead_of_quit(&app) || unsaved::defer_close(&app))
        {
            return;
        }
        if let Err(error) = slint::quit_event_loop() {
            eprintln!("Cannot close launcher: {error}");
        }
    });
    // OS-level close (Alt+F4 / window manager): same guard as the chrome
    // button, so an idle close still quits instead of lingering hidden.
    let weak = app.as_weak();
    app.window().on_close_requested(move || {
        if weak.upgrade().is_some_and(|app| hide_instead_of_quit(&app)) {
            slint::CloseRequestResponse::HideWindow
        } else if weak.upgrade().is_some_and(|app| unsaved::defer_close(&app)) {
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        }
    });
    let weak = app.as_weak();
    let activity = Rc::new(window_activity::Activity::default());
    let focus_weak = app.as_weak();
    activity.add_on_focus(move || {
        if let Some(app) = focus_weak.upgrade() {
            app.invoke_window_focused();
        }
    });
    let skin_host = skin::attach(app, &activity)?;
    let navigate_host = skin_host.clone();
    app.on_navigate(move |index| {
        if let Some(app) = weak.upgrade() {
            app.set_active(index);
            skin::sync_visibility(&app, &navigate_host);
            if index == 1 {
                app.invoke_update_shown();
            }
            if index == 2 {
                app.invoke_stats_shown();
            }
        }
    });
    let weak = app.as_weak();
    let update_host = skin_host.clone();
    app.on_launcher_update(move || {
        if let Some(app) = weak.upgrade() {
            app.set_settings_tab(4);
            app.set_active(3);
            skin::sync_visibility(&app, &update_host);
        }
    });
    // Tauri Shell opens DISCORD_URL through the open_url command; the
    // native footer calls the same shared helper (stats open-site does too).
    app.on_support(|| {
        if let Err(error) = status_ops::open_url(&support_url()) {
            eprintln!("Cannot open support link: {error}");
        }
    });
    let weak = app.as_weak();
    let tab_host = skin_host.clone();
    app.on_settings_tab_changed(move |index| {
        if let Some(app) = weak.upgrade() {
            app.set_settings_tab(index);
            skin::sync_visibility(&app, &tab_host);
        }
    });
    let slim_host = skin_host.clone();
    let slim_weak = app.as_weak();
    app.on_toggle_slim(move |value| {
        if let Some(app) = slim_weak.upgrade() {
            app.set_slim(value);
            skin::sync_visibility(&app, &slim_host);
        }
    });
    match &backend {
        backend::Backend::Fixtures => {
            app.on_browse_skin(|| eprintln!("POC settings: skin browse is a stub (no backend)"));
            app.on_browse_cape(|| eprintln!("POC settings: cape browse is a stub (no backend)"));
        }
        backend::Backend::Core(_) => {
            // Same PNG filter as Tauri `handleBrowsePng`; run off the UI thread
            // so the OS event loop stays live while the dialog is open, then
            // refresh the 3D preview via the UI-thread `skin_preview_sync` hook.
            let weak = app.as_weak();
            app.on_browse_skin(move || {
                crate::pickers::spawn_picker(
                    weak.clone(),
                    crate::pickers::pick_png,
                    |app, picked| {
                        if let Some(path) = picked {
                            app.set_skin_path(path.into());
                            app.set_skin_message("".into());
                            app.invoke_skin_preview_sync();
                        }
                    },
                );
            });
            let weak = app.as_weak();
            app.on_browse_cape(move || {
                crate::pickers::spawn_picker(
                    weak.clone(),
                    crate::pickers::pick_png,
                    |app, picked| {
                        if let Some(path) = picked {
                            app.set_cape_path(path.into());
                            app.set_skin_message("".into());
                            app.invoke_skin_preview_sync();
                        }
                    },
                );
            });
        }
    }
    app.on_upload_skin(|| eprintln!("POC settings: skin upload is a stub (no backend)"));
    app.on_settings_reset(|| eprintln!("POC settings: reset is a stub (no backend)"));
    app.on_settings_save(|| eprintln!("POC settings: save is a stub (no backend)"));
    let frame_host = skin_host.clone();
    app.on_skin_frame_ready(move || frame_host.poll_frame());
    let drag_host = skin_host.clone();
    app.on_skin_drag_state(move |active| drag_host.on_drag_state(active));
    let drag_by_host = skin_host.clone();
    app.on_skin_drag_by(move |dx, dy| drag_by_host.on_drag_by(dx, dy));
    app.global::<SelectSearch>()
        .on_find(|options, search| fixtures::find_option(&options, &search));
    app.global::<MainText>().on_launch_sub(main_ops::launch_sub);
    app.global::<MainText>().on_friendly_error(|raw, context| {
        let context = launcher_core::errors::ErrorContext::from_slug(&context)
            .unwrap_or(launcher_core::errors::ErrorContext::Launch);
        launcher_core::errors::friendly_error(&raw, context)
            .message
            .into()
    });
    app.global::<MainText>()
        .on_maintenance_banner(maintenance_banner);
    let weak = app.as_weak();
    app.on_deploy(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_main_data();
            if !data.needs_setup && unsaved::defer_deploy(&app) {
                return;
            }
            if data.needs_setup {
                app.set_room_message(
                    "POC: подготовка сборки (UpdateScreen вне области этого экрана)." // i18n-ignore: fixture-only POC stub message
                        .into(),
                );
            } else {
                data.launching = true;
                data.phase = "launching".into();
                app.set_main_data(data);
            }
        }
    });
    let weak = app.as_weak();
    app.on_verify(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_main_data();
            data.checking = true;
            app.set_main_data(data);
            let weak = app.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_secs(1), move || {
                if let Some(app) = weak.upgrade() {
                    let mut data = app.get_main_data();
                    data.checking = false;
                    app.set_main_data(data);
                }
            });
        }
    });
    let weak = app.as_weak();
    app.on_join(move |id| {
        if let Some(app) = weak.upgrade() {
            app.set_room_message(
                if app.get_main_data().phase == "running" {
                    tr!(
                        "Запрос передан игре. Результат входа появится в игровом меню.",
                        "Запит передано грі. Результат входу з'явиться в ігровому меню.",
                        "Sent to the game. The join result appears in the in-game menu."
                    )
                } else if id == "lobby" {
                    tr!(
                        "После подготовки игра подключится к лобби.",
                        "Після підготовки гра підключиться до лобі.",
                        "After setup the game joins the lobby."
                    )
                } else {
                    tr!(
                        "После подготовки игра подключится к выбранному матчу.",
                        "Після підготовки гра підключиться до обраного матчу.",
                        "After setup the game joins the selected match."
                    )
                }
                .into(),
            );
            if app.get_main_data().phase != "running" {
                app.invoke_deploy();
            }
        }
    });
    unsaved::wire(app);
    backend.start(app);
    Ok((skin_host, activity))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `std::env` is process-global while libtest runs threads in one
    /// process: serialize the override test so no other test can observe it.
    fn env_serial() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        SERIAL
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn support_url_matches_the_tauri_discord_fallback() {
        let _serial = env_serial();
        unsafe { std::env::remove_var("VITE_DISCORD_URL") };
        // option_env! is baked at compile time; a local build without the
        // Vite var falls back to the same invite the Tauri shell links.
        if option_env!("VITE_DISCORD_URL").is_none() {
            assert_eq!(support_url(), "https://discord.gg/cAUcpeCVDM");
        }
        // The shared allowlist accepts whatever the URL resolves to, so the
        // footer action can never hand open_url a refused scheme.
        assert!(status_ops::validate_open_url(&support_url()).is_ok());
        unsafe {
            std::env::set_var("VITE_DISCORD_URL", "https://example.com/support");
        }
        assert_eq!(support_url(), "https://example.com/support");
        unsafe { std::env::remove_var("VITE_DISCORD_URL") };
    }

    #[test]
    fn busy_close_hides_instead_of_quitting() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        app.show().unwrap();
        // Idle main: the close path quits, the window stays visible.
        let mut data = app.get_main_data();
        data.phase = "idle".into();
        data.launching = false;
        app.set_main_data(data);
        assert!(!hide_instead_of_quit(&app));
        assert!(app.window().is_visible());
        // Running game: the close is absorbed by hiding, like Tauri.
        let mut data = app.get_main_data();
        data.phase = "running".into();
        app.set_main_data(data);
        assert!(hide_instead_of_quit(&app));
        assert!(!app.window().is_visible());
        // Deploy clicked but no game status yet: still hides (Tauri already
        // began the session; only the event has not arrived).
        app.show().unwrap();
        let mut data = app.get_main_data();
        data.phase = "idle".into();
        data.launching = true;
        app.set_main_data(data);
        assert!(hide_instead_of_quit(&app));
        assert!(!app.window().is_visible());
    }

    #[test]
    fn maintenance_banner_avoids_double_print_and_double_period() {
        assert_eq!(
            maintenance_banner("Идут технические работы".into()),
            "Идут технические работы. Матчи откроются после их завершения."
        );
        assert_eq!(
            maintenance_banner("".into()),
            "Идут технические работы. Матчи откроются после их завершения."
        );
        assert_eq!(
            maintenance_banner("Обновляем карту.".into()),
            "Идут технические работы: Обновляем карту. Матчи откроются после их завершения."
        );
        assert_eq!(
            maintenance_banner("Плановое обслуживание".into()),
            "Идут технические работы: Плановое обслуживание. Матчи откроются после их завершения."
        );
    }

    #[test]
    fn window_identity_defaults_and_app_ids_match_desktop_entries() {
        assert_eq!(xdg_app_id(false), "blockfield-launcher");
        assert_eq!(xdg_app_id(true), "blockfield-launcher-dev");
        let desktop = include_str!("../assets/blockfield-launcher.desktop");
        assert!(desktop.contains(&format!("StartupWMClass={}\n", xdg_app_id(false))));
        assert!(desktop.contains(&format!("Icon={}\n", xdg_app_id(false))));
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("window");
        assert_eq!(app.get_chrome_title(), "BLOCKFIELD LAUNCHER");
        let app_slint = include_str!("../ui/app.slint");
        assert!(app_slint.contains(
            "title: root.dev-build ? \"Blockfield Launcher DEV\" : \"Blockfield Launcher\";"
        ));
    }
}
