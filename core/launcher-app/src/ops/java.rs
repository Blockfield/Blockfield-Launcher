//! Java runtime discovery helpers, moved unchanged from
//! `src-tauri/src/commands.rs` (phase 2, no behaviour change).
//!
//! Pure filesystem logic; the Tauri adapter and the later native app share it.
//! The remaining `commands.rs` code (download/verify/launch) imports what it
//! still needs from here.

use std::path::{Path, PathBuf};

pub fn java_exe_name() -> &'static str {
    if cfg!(windows) {
        "javaw.exe"
    } else {
        "java"
    }
}

pub fn bundled_java_path(game_dir: impl AsRef<Path>) -> Option<PathBuf> {
    let java_dir = game_dir.as_ref().join("java");
    let direct = java_dir.join("bin").join(java_exe_name());
    if direct.exists() {
        return Some(direct);
    }

    find_bin_java(&java_dir)
}

pub fn find_bin_java(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if is_bin_java(&path) {
                return Some(path);
            }
        }
    }
    None
}

pub fn is_bin_java(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(java_exe_name()))
        && path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
}

pub fn java_runtime_ready(game_dir: &Path, version: &str) -> bool {
    let java_ver_path = game_dir.join("java").join(".version");
    matches!(std::fs::read_to_string(&java_ver_path), Ok(v) if v.trim() == version)
        && bundled_java_path(game_dir).is_some()
}

/// True for a runtime this launcher installed into any game folder, not one the
/// player picked: only the launcher writes `java/.version`.
fn is_bundled_java(path: &Path) -> bool {
    path.ancestors().skip(1).any(|directory| {
        directory.file_name().is_some_and(|name| name == "java")
            && directory.join(".version").is_file()
    })
}

/// Points the active profile at a freshly installed runtime unless the player
/// chose their own Java. Returns whether the config changed.
pub fn adopt_bundled_java(
    config: &mut launcher_core::config::LauncherConfig,
    installed: &Path,
) -> bool {
    let current = config.active().java_path;
    let current = current.trim();
    if !current.is_empty() && !is_bundled_java(Path::new(current)) {
        return false;
    }
    config.set_active_java(installed.to_string_lossy().to_string());
    true
}

/// Whether [`resolved_java_path`] found no executable and the system has none.
pub fn java_missing(resolved: &str, system_java_available: impl FnOnce() -> bool) -> bool {
    resolved == java_exe_name() && !system_java_available()
}

pub fn resolved_java_path(config: &launcher_core::config::LauncherConfig) -> String {
    let configured = config.java_path.trim();
    if !configured.is_empty() {
        let mut path = PathBuf::from(configured);
        if !path.exists() {
            // User pointed at java.exe — try javaw.exe next to it
            if let Some(javaw) = try_javaw(&path) {
                path = javaw;
            }
        }
        if path.exists() {
            return path.to_string_lossy().to_string();
        }
    }

    bundled_java_path(&config.game_dir)
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|| java_exe_name().to_string())
}

/// If `path` ends with `java.exe`, return `javaw.exe` in the same directory.
pub fn try_javaw(path: &Path) -> Option<PathBuf> {
    if cfg!(windows)
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("java.exe"))
    {
        let javaw = path.with_file_name("javaw.exe");
        if javaw.exists() {
            return Some(javaw);
        }
    }
    None
}

pub fn system_java_available() -> bool {
    launcher_core::host_env::command("java")
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_core::config::{ClientProfile, LauncherConfig};

    fn install_bundled(game: &Path, build: &str) -> PathBuf {
        let java = game.join("java");
        let exe = java.join(build).join("bin").join(java_exe_name());
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        std::fs::write(java.join(".version"), build).unwrap();
        exe
    }

    #[test]
    fn installing_java_keeps_the_players_own_path() {
        let temp = tempfile::tempdir().unwrap();
        let own = temp.path().join("java/jdk-25/bin").join(java_exe_name());
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, b"").unwrap();
        let installed = install_bundled(&temp.path().join("game"), "21.0.12");
        for active_profile in [ClientProfile::Game, ClientProfile::Workshop] {
            let mut config = LauncherConfig {
                active_profile,
                ..LauncherConfig::default()
            };
            config.set_active_java(own.to_string_lossy().to_string());
            assert!(!adopt_bundled_java(&mut config, &installed));
            assert_eq!(config.active().java_path, own.to_string_lossy());
            assert_eq!(resolved_java_path(&config.active()), own.to_string_lossy());
        }
    }

    #[test]
    fn installing_java_replaces_an_empty_or_bundled_path() {
        let temp = tempfile::tempdir().unwrap();
        let other_folder = install_bundled(&temp.path().join("old-game"), "21.0.11");
        let game = temp.path().join("game");
        let removed = game.join("java/21.0.10/bin").join(java_exe_name());
        let installed = install_bundled(&game, "21.0.12");
        for previous in ["".into(), other_folder, removed] {
            let mut config = LauncherConfig::default();
            config.set_active_java(previous.to_string_lossy().to_string());
            assert!(adopt_bundled_java(&mut config, &installed));
            assert_eq!(config.active().java_path, installed.to_string_lossy());
        }
    }

    #[test]
    fn missing_java_is_reported_on_every_platform() {
        let temp = tempfile::tempdir().unwrap();
        let config = LauncherConfig {
            game_dir: temp.path().to_string_lossy().to_string(),
            java_path: String::new(),
            ..LauncherConfig::default()
        };
        let resolved = resolved_java_path(&config);
        assert!(java_missing(&resolved, || false));
        assert!(!java_missing(&resolved, || true));
        assert!(!java_missing("/opt/jdk/bin/java", || false));
    }

    #[test]
    fn bundled_java_path_finds_nested_bin_java() {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("blockfield-java-test-{}-{id}", std::process::id()));
        let exe = root
            .join("java")
            .join("jdk-21")
            .join("bin")
            .join(java_exe_name());

        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();

        assert_eq!(bundled_java_path(&root), Some(exe));

        let _ = std::fs::remove_dir_all(root);
    }
}
