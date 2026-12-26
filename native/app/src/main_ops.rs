//! Main-screen operations run on the core runtime; only property updates return to Slint.
use std::path::Path;
use std::sync::Arc;

use launcher_app::{
    LauncherAppState, VersionCheckResult,
    ops::{install, launch, pack_check},
    rooms::{PendingRoom, pending_room},
};
use launcher_core::tr;
use launcher_net::minecraft;
use slint::ComponentHandle;
use tokio::runtime::Handle;

use crate::{AppWindow, MainData};

/// One pending-invite store per process: the Discord presence loop, the
/// RoomPending auto-join and the manual join flow must see the same target
/// (Tauri keeps a single `PendingRoom` on its app handle).
pub fn shared_pending() -> Arc<PendingRoom> {
    static PENDING: std::sync::OnceLock<Arc<PendingRoom>> = std::sync::OnceLock::new();
    PENDING
        .get_or_init(|| Arc::new(PendingRoom::default()))
        .clone()
}

pub(crate) fn invite_waits() -> bool {
    pending_room(&shared_pending()).is_some()
}

/// Serializes the tests that share the process-wide pending-invite store (and
/// the bridge auto-join one-shot): Rust runs tests on threads, so without
/// this two tests reset and read the store under each other.
#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    SERIAL
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn launch_sub(status: slint::SharedString, progress: i32) -> slint::SharedString {
    let status = if status.is_empty() {
        tr!("ЗАПУСК", "ЗАПУСК", "LAUNCHING")
    } else {
        &status
    };
    let text = if progress < 0 {
        status.to_owned()
    } else {
        format!("{status} · {progress}%")
    };
    // React slices UTF-16 code units, including the percentage suffix.
    String::from_utf16_lossy(&text.encode_utf16().take(64).collect::<Vec<_>>()).into()
}

#[derive(Clone, Copy)]
enum Action {
    Deploy,
    Verify,
    Download,
    Cancel,
}

pub fn attach_fixtures(app: &AppWindow) {
    let weak = app.as_weak();
    app.on_download_modpack(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_main_data();
            data.launching = true;
            data.launch_status = "Downloading fixture pack".into();
            data.progress = 42;
            app.set_main_data(data);
        }
    });
    let weak = app.as_weak();
    app.on_cancel_download(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_main_data();
            data.launching = false;
            data.progress = -1;
            data.launch_status = "".into();
            app.set_main_data(data);
        }
    });
}

pub fn attach(app: &AppWindow, state: Arc<LauncherAppState>, handle: Handle) {
    let pending = shared_pending();
    for action in [
        Action::Deploy,
        Action::Verify,
        Action::Download,
        Action::Cancel,
    ] {
        let weak = app.as_weak();
        let state = state.clone();
        let pending = pending.clone();
        let handle = handle.clone();
        let callback = move || {
            let Some(app) = weak.upgrade() else { return };
            let mut data = app.get_main_data();
            if !matches!(action, Action::Cancel) {
                if data.checking
                    || data.launching
                    || data.phase != "idle"
                    || (!matches!(action, Action::Verify)
                        && (!data.checked || data.profile_changing || data.profile_blocked))
                {
                    return;
                }
                // Tauri MainScreen parity: ОБНОВИТЬ / ПОДГОТОВИТЬ (and explicit
                // download) route to UpdateScreen so the user gets full progress,
                // mirror status and cancel. Play intent (saved room invite) arms
                // auto-launch after sync; plain ОБНОВИТЬ syncs only (launcher#156).
                if matches!(action, Action::Download)
                    || (matches!(action, Action::Deploy) && data.needs_setup)
                {
                    let auto_launch = join_continues(action, &pending);
                    app.invoke_open_updates(auto_launch);
                    return;
                }
                if matches!(action, Action::Deploy) && crate::unsaved::defer_deploy(&app) {
                    return;
                }
                data.check_error = "".into();
                data.launch_error = "".into();
                data.verify_note = "".into();
                crate::backend::bump_pack_check_gen();
                data.launch_stale = false;
                if matches!(action, Action::Verify) {
                    data.checking = true;
                } else {
                    data.launching = true;
                    data.launch_status = tr!("ЗАПУСК", "ЗАПУСК", "LAUNCHING").into();
                    data.progress = -1;
                }
                app.set_main_data(data.clone());
            }
            let weak = weak.clone();
            let state = state.clone();
            let pending = pending.clone();
            handle.spawn(async move {
                if matches!(action, Action::Cancel) {
                    if let Err(error) = install::cancel_download(&state).await {
                        eprintln!("cancel_download: {error}");
                    }
                    return;
                }
                let result = run(action, &state, &pending, &weak).await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let mut data = app.get_main_data();
                    data.checking = false;
                    data.launching = false;
                    let mut route_updates: Option<bool> = None;
                    let restore_hidden = !matches!(action, Action::Verify)
                        && !matches!(result, Ok(RunOutcome::Launched));
                    match result {
                        Ok(RunOutcome::Verified { version, repaired }) => {
                            crate::update::apply_version_patch(&app, &version);
                            apply_version(&mut data, version);
                            data.verify_note = repaired.map(verify_note).unwrap_or_default().into();
                        }
                        Ok(RunOutcome::Launched) => {}
                        Ok(RunOutcome::RouteToUpdates {
                            version,
                            auto_launch,
                        }) => {
                            if let Some(version) = version {
                                crate::update::apply_version_patch(&app, &version);
                                apply_version(&mut data, version);
                            }
                            data.launch_status = "".into();
                            data.progress = -1;
                            route_updates = Some(auto_launch);
                        }
                        Err(error) if matches!(action, Action::Verify) => {
                            data.check_error = error.into()
                        }
                        Err(error) => {
                            data.launch_stale = error.contains("PACK_STALE");
                            data.launch_error = error.into();
                            crate::bridge::clear_room_message(&app);
                        }
                    }
                    data.pending_room = invite_waits();
                    app.set_main_data(data);
                    if restore_hidden && !app.window().is_visible() {
                        crate::single_instance::focus_window(&app);
                    }
                    if let Some(auto_launch) = route_updates {
                        app.invoke_open_updates(auto_launch);
                        return;
                    }
                    // Pack check done / launch idle: a still-waiting invite
                    // retries now (Tauri MainScreen.tsx pending-room effect).
                    crate::bridge::retry_pending_join(&app);
                });
            });
        };
        match action {
            Action::Deploy => app.on_deploy(callback),
            Action::Verify => app.on_verify(callback),
            Action::Download => app.on_download_modpack(callback),
            Action::Cancel => app.on_cancel_download(callback),
        }
    }
    let weak = app.as_weak();
    app.on_retry_join(move || {
        // main.slint `changed workshop`: the profile flipped back to Game.
        if let Some(app) = weak.upgrade() {
            crate::bridge::retry_pending_join(&app);
        }
    });
    let weak = app.as_weak();
    app.on_join(move |id| {
        let Some(app) = weak.upgrade() else { return };
        if app.get_main_data().phase == "idle" && crate::unsaved::defer_join(&app, &id) {
            return;
        }
        // A join was attempted: consume the auto-join one-shot so later
        // state changes do not rejoin the same invite (Tauri `handledRoom`).
        crate::bridge::note_join(&id);
        let state = state.clone();
        let pending = pending.clone();
        let weak = weak.clone();
        handle.spawn_blocking(move || {
            let running = state.game.snapshot().phase == launcher_core::game::GamePhase::Running;
            let result = if running {
                launcher_app::rooms::join_running_room(&state, id.to_string())
                    .and_then(|()| launcher_app::rooms::select_room(&state, &pending, None))
            } else {
                launcher_app::rooms::select_room(&state, &pending, Some(id.to_string()))
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                let mut data = app.get_main_data();
                data.pending_room = invite_waits();
                app.set_main_data(data);
                app.set_room_message_raw(result.as_ref().err().cloned().unwrap_or_default().into());
                app.set_room_message(match result {
                    Ok(()) if running => tr!(
                        "Запрос передан игре. Результат входа появится в игровом меню.",
                        "Запит передано грі. Результат входу з'явиться в ігровому меню.",
                        "Sent to the game. The join result appears in the in-game menu."
                    )
                    .into(),
                    Ok(()) => {
                        app.invoke_deploy();
                        if id == "lobby" {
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
                        .into()
                    }
                    Err(_) => tr!(
                        "Не удалось принять приглашение. Попробуй ещё раз.",
                        "Не вдалося прийняти запрошення. Спробуй ще раз.",
                        "Couldn't accept the invite. Try again."
                    )
                    .into(),
                });
            });
        });
    });
}

enum RunOutcome {
    Verified {
        version: VersionCheckResult,
        repaired: Option<usize>,
    },
    Launched,
    RouteToUpdates {
        version: Option<VersionCheckResult>,
        auto_launch: bool,
    },
}

/// Tauri `MainScreen.tsx` launch recovery: `PACK_STALE` / `PACK_REPAIR` from
/// `launch_game` route straight to `UpdateScreen` with one-shot auto-launch.
pub fn is_pack_recovery_error(error: &str) -> bool {
    error.contains("PACK_STALE") || error.contains("PACK_REPAIR")
}

async fn run(
    action: Action,
    state: &LauncherAppState,
    pending: &PendingRoom,
    weak: &slint::Weak<AppWindow>,
) -> Result<RunOutcome, String> {
    if matches!(action, Action::Verify) {
        let (version, repaired) = check(state).await?;
        return Ok(RunOutcome::Verified { version, repaired });
    }
    // `Action::Download` and `Action::Deploy` with `needs_setup == true`
    // (ОБНОВИТЬ / ПОДГОТОВИТЬ) pre-route above via `join_continues`. Only a
    // Play-intent `Deploy` (`!needs_setup`, i.e. button showed ИГРАТЬ) reaches
    // here, matching Tauri `MainScreen.tsx:160,174` (`onPlay()` -> `goUpdate(true)`).
    // `launch()` performs the manifest freshness, pack integrity, Java, and
    // runtime checks in a single overlapped wave with Drasl auth and RakNet
    // probing, returning PACK_STALE / PACK_REPAIR to route to UpdateScreen
    // without duplicating disk scans or serializing network RTTs.
    let auto_launch = matches!(action, Action::Deploy);
    match launch(state, pending, weak).await {
        Ok(()) => Ok(RunOutcome::Launched),
        Err(error) if is_pack_recovery_error(&error) => Ok(RunOutcome::RouteToUpdates {
            version: None,
            auto_launch,
        }),
        Err(error) => Err(error),
    }
}

/// Invite auto-join continuation: only a deploy with a saved invite proceeds
/// into launch after the pack sync; a manual download stays on the done
/// version, like Tauri's Play-triggered-only auto-launch.
fn join_continues(action: Action, pending: &PendingRoom) -> bool {
    matches!(action, Action::Deploy) && pending_room(pending).is_some()
}

async fn launch(
    state: &LauncherAppState,
    pending: &PendingRoom,
    weak: &slint::Weak<AppWindow>,
) -> Result<(), String> {
    let hide = weak.clone();
    let restore = weak.clone();
    launch::launch_game(
        state,
        pending,
        launcher_version(),
        launch::LaunchWindow {
            hide: Box::new(move || {
                let _ = hide.upgrade_in_event_loop(|app| {
                    let _ = app.hide();
                });
            }),
            restore: Box::new(move || {
                let _ = restore.upgrade_in_event_loop(|app| {
                    crate::single_instance::focus_window(&app);
                });
            }),
        },
    )
    .await
}

async fn check(state: &LauncherAppState) -> Result<(VersionCheckResult, Option<usize>), String> {
    let profile = state.config.read().await.active_profile;
    let version = pack_check::check_modpack_version(state, |dir, meta| {
        let loader = meta
            .loader
            .as_ref()
            .map(|loader| minecraft::loader_version_id(&meta.minecraft, loader));
        loader
            .as_ref()
            .is_none_or(|id| minecraft::loader_profile_exists(dir, id))
            && minecraft::has_launch_dependencies(dir, &meta.minecraft, loader.as_deref())
    })
    .await?;
    let mut repaired_count = None;
    if !version.needs_update && version.java_ok && version.loader_ok {
        // `verify_files` returns the runtime files it already healed; only
        // `Err` is a failure. A non-empty list must not fail the check.
        let game_dir =
            std::path::PathBuf::from(state.config.read().await.active().game_dir.clone());
        let repaired = install::verify_files(state, Some(profile)).await;
        repaired_count = Some(handle_verify_result(repaired, &game_dir)?);
    }
    Ok((version, repaired_count))
}

/// `verify_files` reports healed runtime paths via `Ok`; only `Err` fails verification.
fn handle_verify_result(
    repaired: Result<Vec<String>, String>,
    game_dir: &Path,
) -> Result<usize, String> {
    let repaired = repaired?;
    if !repaired.is_empty() {
        eprintln!(
            "[check] repaired {} runtime files: {}",
            repaired.len(),
            format_repaired(game_dir, &repaired),
        );
    }
    Ok(repaired.len())
}

fn verify_note(repaired: usize) -> String {
    if repaired == 0 {
        tr!("Файлы в порядке", "Файли в порядку", "All files are OK").into()
    } else {
        tr!(
            format!("Восстановлено: {repaired}"),
            format!("Відновлено: {repaired}"),
            format!("Restored: {repaired}")
        )
    }
}

/// Log-friendly repaired list: no absolute home paths, capped at 10 entries.
fn format_repaired(game_dir: &Path, repaired: &[String]) -> String {
    const LIMIT: usize = 10;
    let shown: Vec<String> = repaired
        .iter()
        .take(LIMIT)
        .map(|path| display_repaired_path(game_dir, path))
        .collect();
    if repaired.len() > LIMIT {
        format!("{} (+{} more)", shown.join(", "), repaired.len() - LIMIT)
    } else {
        shown.join(", ")
    }
}

/// Strip the game dir so logs keep relative paths; fall back to the file
/// name so an unexpected absolute path never leaks the OS home dir.
fn display_repaired_path(game_dir: &Path, path: &str) -> String {
    let parsed = Path::new(path);
    if let Ok(relative) = parsed.strip_prefix(game_dir) {
        return relative.to_string_lossy().to_string();
    }
    parsed
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

pub(crate) fn needs_setup(version: &VersionCheckResult) -> bool {
    version.needs_update || !version.java_ok || !version.loader_ok
}

pub(crate) fn apply_version(data: &mut MainData, version: VersionCheckResult) {
    data.checked = true;
    data.needs_update = version.needs_update;
    data.needs_setup = needs_setup(&version);
    data.installed = version.installed_version.into();
    data.latest = version.remote_version.into();
    data.size = crate::units::pack_size(version.total_size).into();
    if data.needs_setup {
        data.verify_note = "".into();
    }
}

pub(crate) fn launcher_version() -> &'static str {
    // Own crate version on the native release line; keep in sync with
    // `update::launcher_version` (same value, same source).
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn join_continues_into_launch_only_for_pending_deploys() {
        // After a join-triggered deploy finishes the pack sync, the saved
        // room continues into launch (Tauri auto-launch-after-sync,
        // src/lib/auto-launch.ts + UpdateScreen effect, ported as
        // ops::launch::should_auto_launch_after_sync); a manual download or
        // a deploy with no invite stays on the done version.
        let _serial = super::test_serial();
        let pending = super::shared_pending();
        *pending.0.lock().unwrap() = None;
        assert!(!super::join_continues(super::Action::Deploy, &pending));
        *pending.0.lock().unwrap() = Some("room-1".to_owned());
        assert!(super::join_continues(super::Action::Deploy, &pending));
        assert!(!super::join_continues(super::Action::Download, &pending));
        assert!(!super::join_continues(super::Action::Verify, &pending));
        assert!(!super::join_continues(super::Action::Cancel, &pending));
        *pending.0.lock().unwrap() = None;
    }

    #[test]
    fn pack_recovery_errors_detect_stale_and_repair() {
        assert!(super::is_pack_recovery_error(
            "PACK_STALE: installed pack is outdated"
        ));
        assert!(super::is_pack_recovery_error(
            "PACK_REPAIR: pack files changed or are missing."
        ));
        assert!(!super::is_pack_recovery_error("Java exited with status 1"));
    }

    #[test]
    fn launch_sub_matches_react_slice_and_suffix() {
        assert_eq!(super::launch_sub("".into(), -1), "ЗАПУСК");
        assert_eq!(super::launch_sub("Файлы".into(), 42), "Файлы · 42%");
        let status = "Я".repeat(62);
        assert_eq!(
            super::launch_sub(status.into(), 42),
            format!("{} ·", "Я".repeat(62))
        );
        assert_eq!(
            super::launch_sub("😀".repeat(33).into(), -1),
            "😀".repeat(32)
        );
        assert_eq!(super::launcher_version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn repaired_files_do_not_fail_verification() {
        // `verify_files` returns healed runtime paths via `Ok`; only `Err`
        // is a failure. A non-empty repaired list still verifies.
        use std::path::PathBuf;
        let game_dir = PathBuf::from("/tmp/game-profile");
        assert_eq!(super::handle_verify_result(Ok(vec![]), &game_dir), Ok(0));
        assert_eq!(
            super::handle_verify_result(Ok(vec!["mods/a.jar".to_string()]), &game_dir),
            Ok(1)
        );
        assert_eq!(super::verify_note(0), "Файлы в порядке");
        assert_eq!(super::verify_note(3), "Восстановлено: 3");
        assert_eq!(
            super::handle_verify_result(Err("boom".to_string()), &game_dir).unwrap_err(),
            "boom"
        );
        // Absolute paths lose the game-dir prefix so logs keep no home dir.
        assert_eq!(
            super::format_repaired(
                &game_dir,
                &["/tmp/game-profile/libraries/a.jar".to_string()]
            ),
            "libraries/a.jar"
        );
        assert_eq!(
            super::format_repaired(&game_dir, &["/other/home/x.jar".to_string()]),
            "x.jar"
        );
        // Long lists cap at 10 entries with a remainder count.
        let many: Vec<String> = (0..12).map(|i| format!("mods/{i}.jar")).collect();
        let formatted = super::format_repaired(&PathBuf::from("game"), &many);
        assert!(formatted.contains("(+2 more)"), "{formatted}");
        assert_eq!(formatted.split(", ").count(), 10);
    }
}
