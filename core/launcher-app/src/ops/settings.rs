//! Settings/profile commands, moved unchanged from `src-tauri/src/commands.rs`
//! (phase 2, no behaviour change). The Tauri-only input (the app data dir the
//! `save_settings` wrapper resolves via `AppHandle`) arrives as a plain path.

use super::java::bundled_java_path;
use crate::LauncherAppState;
use launcher_core::config::{ClientProfile, LauncherConfig};
use std::path::{Path, PathBuf};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsResponse {
    #[serde(flatten)]
    config: LauncherConfig,
    max_ram_mb: u32,
}

pub fn load_settings(state: &LauncherAppState) -> Result<SettingsResponse, String> {
    Ok(settings_response(state.config.blocking_read().active()))
}

pub async fn select_profile(
    state: &LauncherAppState,
    profile: ClientProfile,
) -> Result<SettingsResponse, String> {
    let _operation = state
        .operation
        .try_lock()
        .map_err(|_| "Дождитесь завершения текущей операции.")?; // i18n-ignore: internal PROFILE_ERRORS lookup key
    if state.game.is_busy() {
        return Err(
            "Закройте игру перед сменой профиля." // i18n-ignore: internal PROFILE_ERRORS lookup key
                .into(),
        );
    }
    let mut current = state.config.write().await;
    let mut updated = current.clone();
    updated.active_profile = profile;
    launcher_core::config::save_config(&state.app_data_dir, &updated)?;
    *current = updated;
    // Drop cached pack manifest from the previous profile so status probes and
    // checks never read a stale cross-profile server address.
    *state.pack.write().await = None;
    Ok(settings_response(current.active()))
}

/// Saves the launcher language and points `options.txt` in every game folder at it.
/// `Err` means the language was not saved and nothing changed; `Ok` lists the options files that
/// could not be updated. A missing options file is seeded on first launch instead.
pub fn save_language(
    state: &LauncherAppState,
    lang: launcher_core::i18n::Lang,
) -> Result<Vec<String>, String> {
    let mut errors = Vec::new();
    let mut config = state.config.blocking_write();
    let updated = LauncherConfig {
        ui_lang: lang.code().into(),
        ..config.clone()
    };
    launcher_core::config::save_config(&state.app_data_dir, &updated)?;
    *config = updated;
    for dir in config.game_dirs() {
        if !dir.is_empty() {
            if let Err(error) = super::launch::set_game_language(Path::new(dir), lang.game_code()) {
                errors.push(format!("{dir}/options.txt: {error}"));
            }
        }
    }
    Ok(errors)
}

pub fn save_settings(
    state: &LauncherAppState,
    app_data_dir: &PathBuf,
    config: LauncherConfig,
) -> Result<(), String> {
    let _operation = state
        .operation
        .try_lock()
        .map_err(|_| "Дождитесь завершения текущей операции.")?; // i18n-ignore: internal PROFILE_ERRORS lookup key
    if state.game.is_busy() {
        return Err(
            "Закройте игру перед изменением настроек." // i18n-ignore: internal PROFILE_ERRORS lookup key
                .into(),
        );
    }
    let mut current = state.config.blocking_write();
    if config.active_profile != current.active_profile {
        return Err(
            "Профиль изменился. Откройте настройки заново." // i18n-ignore: internal PROFILE_ERRORS lookup key
                .into(),
        );
    }
    let directory = config.game_dir.clone();
    let java = config.java_path.clone();
    if java.trim() != current.active().java_path.trim()
        && !java.trim().is_empty()
        && !Path::new(java.trim()).is_file()
    {
        return Err("Selected Java executable does not exist".to_string());
    }
    // The settings form does not own the account.
    let mut config = LauncherConfig {
        workshop_server: config.workshop_server,
        ram_mb: config.ram_mb,
        lang: config.lang,
        ui_lang: config.ui_lang,
        pre_launch_command: config.pre_launch_command,
        post_exit_command: config.post_exit_command,
        hide_while_playing: config.hide_while_playing,
        discord_presence: config.discord_presence,
        force_tcp: config.force_tcp,
        ..current.clone()
    };
    config.set_active_paths(directory, java);
    launcher_core::config::save_config(app_data_dir, &config)?;
    *current = config;
    Ok(())
}

fn settings_response(mut config: LauncherConfig) -> SettingsResponse {
    for secret in [
        &mut config.access_token,
        &mut config.client_token,
        &mut config.api_token,
        &mut config.skin_password,
    ] {
        secret.clear();
    }
    // Auto-detect bundled Java if path is empty
    if config.java_path.is_empty() {
        if let Some(bundled) = bundled_java_path(&config.game_dir) {
            config.java_path = bundled.to_string_lossy().to_string();
        }
    }
    SettingsResponse {
        config,
        max_ram_mb: launcher_core::config::max_ram_mb(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_state;
    use super::*;
    use launcher_core::config::load_config;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("blockfield-{name}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_settings_redacts_secrets_and_reports_max_ram() {
        let dir = temp_dir("settings");
        let config = LauncherConfig {
            access_token: "secret-a".into(),
            client_token: "secret-c".into(),
            api_token: "secret-t".into(),
            skin_password: "secret-s".into(),
            ..LauncherConfig::default()
        };
        let state = test_state(dir, config);
        let response = load_settings(&state).unwrap();
        assert_eq!(response.config.access_token, "");
        assert_eq!(response.config.client_token, "");
        assert_eq!(response.config.api_token, "");
        assert_eq!(response.config.skin_password, "");
        assert_eq!(response.max_ram_mb, launcher_core::config::max_ram_mb());
    }

    #[tokio::test]
    async fn select_profile_switches_profile_and_persists_it() {
        let dir = temp_dir("profile");
        let state = test_state(dir.clone(), LauncherConfig::default());
        assert_eq!(
            state.config.read().await.active_profile,
            ClientProfile::Game
        );
        let response = select_profile(&state, ClientProfile::Workshop)
            .await
            .unwrap();
        assert_eq!(response.config.active_profile, ClientProfile::Workshop);
        assert_eq!(
            state.config.read().await.active_profile,
            ClientProfile::Workshop
        );
        assert_eq!(load_config(&dir).active_profile, ClientProfile::Workshop);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn select_profile_clears_cached_pack_from_previous_profile() {
        let dir = temp_dir("profile-pack-clear");
        let state = test_state(dir.clone(), LauncherConfig::default());
        *state.pack.write().await = Some(crate::PackState {
            profile: ClientProfile::Workshop,
            info: launcher_net::pack::LauncherInfo {
                pack: String::new(),
                server: "workshop.blockfield.pro:25565".into(),
                installer: launcher_net::pack::Artifact {
                    url: String::new(),
                    sha256: String::new(),
                    source: None,
                },
                bootstrap: launcher_net::pack::Artifact {
                    url: String::new(),
                    sha256: String::new(),
                    source: None,
                },
                java: Default::default(),
                skins: None,
                pack_mirrors: Vec::new(),
            },
            meta: launcher_net::pack::PackMeta {
                version: "1.0".into(),
                index_hash: "hash".into(),
                minecraft: "1.21.1".into(),
                loader: None,
            },
        });
        select_profile(&state, ClientProfile::Game).await.unwrap();
        assert!(
            state.pack.read().await.is_none(),
            "switching profiles must drop stale PackState from the previous profile"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_settings_validates_profile_and_java_then_applies() {
        let dir = temp_dir("save");
        let state = test_state(dir.clone(), LauncherConfig::default());

        // Stale form: the profile changed since the form was opened.
        let stale = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            ..LauncherConfig::default()
        };
        assert_eq!(
            save_settings(&state, &dir, stale).unwrap_err(),
            "Профиль изменился. Откройте настройки заново."
        );

        // Java path that does not exist.
        let bad_java = LauncherConfig {
            java_path: "/nonexistent/java".into(),
            ..LauncherConfig::default()
        };
        assert_eq!(
            save_settings(&state, &dir, bad_java).unwrap_err(),
            "Selected Java executable does not exist"
        );

        // Valid change applies to the active profile and persists.
        let game_dir = dir.join("game");
        std::fs::create_dir_all(&game_dir).unwrap();
        // Fresh default RAM must save on any host (clamped to it above).
        let good = LauncherConfig {
            game_dir: game_dir.to_string_lossy().to_string(),
            ..LauncherConfig::default()
        };
        save_settings(&state, &dir, good).unwrap();
        let active = state.config.blocking_read().active();
        assert_eq!(active.game_dir, game_dir.to_string_lossy());
        assert_eq!(active.ram_mb, LauncherConfig::default().ram_mb);
        assert_eq!(load_config(&dir).ram_mb, active.ram_mb);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_language_writes_config_and_both_game_options() {
        let dir = temp_dir("lang");
        let game = dir.join("game");
        let workshop = dir.join("workshop");
        for path in [&game, &workshop] {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("options.txt"), "lang:ru_ru\nfov:0.0\n").unwrap();
        }
        let config = LauncherConfig {
            game_dir: game.to_string_lossy().into(),
            workshop_game_dir: workshop.to_string_lossy().into(),
            ..LauncherConfig::default()
        };
        let state = test_state(dir.clone(), config);
        let errors = save_language(&state, launcher_core::i18n::Lang::Uk).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(load_config(&dir).ui_lang, "uk");
        for path in [&game, &workshop] {
            let options = std::fs::read_to_string(path.join("options.txt")).unwrap();
            assert!(
                options.contains("lang:uk_ua") && !options.contains("lang:ru_ru"),
                "{options}"
            );
        }
    }

    #[test]
    fn unsaved_language_changes_nothing() {
        let dir = temp_dir("lang-unsaved");
        let game = dir.join("game");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("options.txt"), "lang:ru_ru\n").unwrap();
        let not_a_directory = dir.join("file");
        std::fs::write(&not_a_directory, "").unwrap();
        let config = LauncherConfig {
            game_dir: game.to_string_lossy().into(),
            ui_lang: "ru".into(),
            ..LauncherConfig::default()
        };
        let state = test_state(not_a_directory, config);

        assert!(save_language(&state, launcher_core::i18n::Lang::Uk).is_err());

        assert_eq!(state.config.blocking_read().ui_lang, "ru");
        let options = std::fs::read_to_string(game.join("options.txt")).unwrap();
        assert!(options.contains("lang:ru_ru"), "{options}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
