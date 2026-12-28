use crate::tr;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientProfile {
    #[default]
    Game,
    Workshop,
    TestGame,
    TestWorkshop,
}

impl ClientProfile {
    pub fn new(workshop: bool, test: bool) -> Self {
        match (workshop, test) {
            (false, false) => Self::Game,
            (true, false) => Self::Workshop,
            (false, true) => Self::TestGame,
            (true, true) => Self::TestWorkshop,
        }
    }

    pub fn is_workshop(self) -> bool {
        matches!(self, Self::Workshop | Self::TestWorkshop)
    }

    /// The test server: its own pack, folders and server address.
    pub fn is_test(self) -> bool {
        matches!(self, Self::TestGame | Self::TestWorkshop)
    }
}

fn legacy_auto_update() -> bool {
    true
}

/// Launcher configuration persisted in Tauri's app data directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherConfig {
    /// Absolute path to the game directory where modpack files are installed
    pub game_dir: String,
    #[serde(default)]
    pub active_profile: ClientProfile,
    #[serde(default)]
    pub workshop_game_dir: String,
    #[serde(default)]
    pub workshop_java_path: String,
    #[serde(default)]
    pub test_game_dir: String,
    #[serde(default)]
    pub test_java_path: String,
    #[serde(default)]
    pub test_workshop_game_dir: String,
    #[serde(default)]
    pub test_workshop_java_path: String,
    #[serde(default = "default_workshop_server")]
    pub workshop_server: String,
    /// Absolute path to the Java runtime executable
    pub java_path: String,
    /// Allocated RAM in megabytes
    pub ram_mb: u32,
    /// Always written as `true`: launchers up to 2.3.3 cannot read settings
    /// without this key and would fall back to defaults, losing the sign-in.
    #[serde(
        rename = "autoUpdate",
        skip_deserializing,
        default = "legacy_auto_update"
    )]
    pub legacy_auto_update: bool,
    /// UI language code ("en", "ru", "uk")
    pub lang: String,
    /// Drasl player name, exact case as returned by the auth server. Kept after logout to prefill login.
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub player_uuid: String,
    /// Yggdrasil session; empty when logged out.
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub client_token: String,
    /// Drasl API v3 token for skin uploads and password changes.
    #[serde(default)]
    pub api_token: String,
    #[serde(default)]
    pub pre_launch_command: String,
    #[serde(default)]
    pub post_exit_command: String,
    #[serde(default)]
    pub hide_while_playing: bool,
    #[serde(default = "presence_enabled")]
    pub discord_presence: bool,
    /// Skip RakNet (UDP 25566) and connect to the Game proxy over TCP 25565.
    #[serde(default)]
    pub force_tcp: bool,
    /// Legacy launcher-generated Drasl password; only read to migrate the account, then cleared.
    #[serde(default)]
    pub skin_password: String,
    /// Account `skin_password` belongs to, set once another account signs in; empty means `username`.
    #[serde(default)]
    pub skin_username: String,
    /// Launcher and game language picked by the player ("ru", "uk", "en"). Empty until the
    /// first start of a launcher that has the setting; the legacy `lang` field was never chosen.
    #[serde(default)]
    pub ui_lang: String,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        // Runtime first (dotenvy for local dev), then compile-time (CI build), then hardcoded.
        let game_dir = default_game_dir();
        let workshop_game_dir = sibling_directory(&game_dir, "Workshop");
        Self {
            test_game_dir: sibling_directory(&game_dir, "Test"),
            test_java_path: String::new(),
            test_workshop_game_dir: sibling_directory(&workshop_game_dir, "Test"),
            test_workshop_java_path: String::new(),
            game_dir,
            active_profile: ClientProfile::Game,
            workshop_game_dir,
            workshop_java_path: String::new(),
            workshop_server: default_workshop_server(),
            java_path: String::new(),
            ram_mb: std::env::var("BLOCKFIELD_DEFAULT_RAM_MB")
                .ok()
                .and_then(|v| v.parse().ok())
                .or_else(|| option_env!("BLOCKFIELD_DEFAULT_RAM_MB").and_then(|v| v.parse().ok()))
                // Overrides keep their value (validated on save); the shipped
                // default must fit this host or a fresh install cannot save.
                .unwrap_or_else(default_ram_mb),
            legacy_auto_update: legacy_auto_update(),
            lang: std::env::var("BLOCKFIELD_DEFAULT_LANG")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| option_env!("BLOCKFIELD_DEFAULT_LANG").map(String::from))
                .unwrap_or_else(|| "en".to_string()),
            username: String::new(),
            player_uuid: String::new(),
            access_token: String::new(),
            client_token: String::new(),
            api_token: String::new(),
            pre_launch_command: String::new(),
            post_exit_command: String::new(),
            hide_while_playing: false,
            discord_presence: true,
            force_tcp: false,
            skin_password: String::new(),
            skin_username: String::new(),
            ui_lang: String::new(),
        }
    }
}

impl LauncherConfig {
    /// Keep the legacy game directory in persisted settings; only operation snapshots use the
    /// selected directory. Accounts and launcher preferences remain shared.
    pub fn active(&self) -> Self {
        let mut config = self.clone();
        let (directory, java) = config.active_paths_mut();
        let (directory, java) = (directory.clone(), java.clone());
        config.game_dir = directory;
        config.java_path = java;
        config
    }

    fn active_paths_mut(&mut self) -> (&mut String, &mut String) {
        match self.active_profile {
            ClientProfile::Game => (&mut self.game_dir, &mut self.java_path),
            ClientProfile::Workshop => (&mut self.workshop_game_dir, &mut self.workshop_java_path),
            ClientProfile::TestGame => (&mut self.test_game_dir, &mut self.test_java_path),
            ClientProfile::TestWorkshop => (
                &mut self.test_workshop_game_dir,
                &mut self.test_workshop_java_path,
            ),
        }
    }

    pub fn game_dirs(&self) -> [&str; 4] {
        [
            &self.game_dir,
            &self.workshop_game_dir,
            &self.test_game_dir,
            &self.test_workshop_game_dir,
        ]
    }

    /// Operations fall back to the bundled runtime, so a Java path whose runtime was
    /// deleted must not block them, least of all the update that reinstalls Java.
    pub fn validated_active(&self) -> Result<Self, String> {
        let mut config = self.clone();
        config.drop_missing_java();
        validate_config(&config)?;
        Ok(config.active())
    }

    /// The stored path stays untouched: Java on an unmounted drive must come back with it.
    fn drop_missing_java(&mut self) {
        for path in [
            &mut self.java_path,
            &mut self.workshop_java_path,
            &mut self.test_java_path,
            &mut self.test_workshop_java_path,
        ] {
            if !path.trim().is_empty() && !Path::new(path.trim()).is_file() {
                log::warn!("Ignoring missing Java executable: {path}");
                path.clear();
            }
        }
    }

    pub fn set_active_paths(&mut self, directory: String, java: String) {
        let (active_directory, active_java) = self.active_paths_mut();
        *active_directory = directory;
        *active_java = java;
    }

    pub fn set_active_java(&mut self, java: String) {
        *self.active_paths_mut().1 = java;
    }

    pub fn bridge_dir(&self, app_data_dir: &Path) -> PathBuf {
        if self.active_profile.is_workshop() {
            app_data_dir.join("workshop")
        } else {
            app_data_dir.to_path_buf()
        }
    }

    pub fn target(&self, game_server: &str) -> Result<Option<String>, String> {
        if self.active_profile != ClientProfile::Workshop {
            return Ok((!game_server.trim().is_empty()).then(|| game_server.trim().to_owned()));
        }
        let server = self.workshop_server.trim();
        if server.is_empty() {
            return Err(
                "Укажите адрес мастерской в настройках выбранного профиля." // i18n-ignore: internal PROFILE_ERRORS lookup key
                    .into(),
            );
        }
        // Offline (or never-checked) launch: no Game host to compare against.
        // Only the built-in Workshop host is trusted then; a custom address
        // could be the Game host, so it waits for an online check.
        if game_server.trim().is_empty() {
            // Exact match: the same host on another port can route to Game.
            server_host(server)?;
            if server == DEFAULT_WORKSHOP_SERVER {
                return Ok(Some(server.to_owned()));
            }
            return Err(
                tr!(
                    "Нет связи с сервером: свой адрес мастерской проверяется онлайн. Подключись к сети или верни стандартный адрес.",
                    "Немає зв'язку із сервером: власна адреса майстерні перевіряється онлайн. Підключися до мережі або поверни стандартну адресу.",
                    "No connection: a custom workshop address is checked online. Connect to the network or restore the default address."
                )
                    .into(),
            );
        }
        if server_host(server)? == server_host(game_server)? {
            return Err(
                "Мастерской нужен отдельный адрес: смена порта игрового адреса не меняет профиль." // i18n-ignore: internal PROFILE_ERRORS lookup key
                    .into(),
            );
        }
        Ok(Some(server.to_owned()))
    }

    /// Status-card probe target for the Workshop profile: the configured
    /// Workshop address, format-checked. Unlike `target()` there is no
    /// Game-host cross-check — the Workshop pack's own server is this host
    /// by design, so reusing that guard here refuses the probe as soon as
    /// the pack cache refreshes and the card flips to unavailable (#155).
    /// The cross-check stays a launch-time guard in `target()`.
    pub fn workshop_probe_target(&self) -> Result<String, String> {
        let server = self.workshop_server.trim();
        if server.is_empty() {
            return Err(
                "Укажите адрес мастерской в настройках выбранного профиля." // i18n-ignore: internal PROFILE_ERRORS lookup key
                    .into(),
            );
        }
        server_host(server)?;
        Ok(server.to_owned())
    }
}

fn default_workshop_server() -> String {
    default_workshop_server_from(
        std::env::var("BLOCKFIELD_WORKSHOP_SERVER").ok(),
        option_env!("BLOCKFIELD_WORKSHOP_SERVER"),
    )
}

/// Env/compile-time override for the default Workshop address. Empty values
/// behave as unset so `BLOCKFIELD_WORKSHOP_SERVER=""` cannot blank the default
/// or the load_config migration that fills it in.
fn default_workshop_server_from(env: Option<String>, compiled: Option<&str>) -> String {
    env.filter(|value| !value.trim().is_empty())
        .or_else(|| {
            compiled
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| DEFAULT_WORKSHOP_SERVER.to_string())
}

/// The proxy picks the Workshop backend by inbound RakNet port: 25567 is the
/// Workshop, any other port (25566) is the game.
const DEFAULT_WORKSHOP_SERVER: &str = "raknet;workshop.blockfield.pro:25567";
/// Earlier shipped defaults, replaced on load: the TCP one (up to launcher
/// 1.0.17; the proxy refuses TCP logins) and RakNet 25566, which the proxy
/// routes to the game since it routes by port.
const LEGACY_WORKSHOP_SERVERS: [&str; 2] = [
    "workshop.blockfield.pro:25565",
    "raknet;workshop.blockfield.pro:25566",
];

fn sibling_directory(game_dir: &str, suffix: &str) -> String {
    let path = Path::new(game_dir);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}-{suffix}"))
        .to_string_lossy()
        .into_owned()
}

pub fn server_host(address: &str) -> Result<String, String> {
    let address = address
        .trim()
        .strip_prefix("raknet;")
        .unwrap_or(address.trim());
    let invalid = || {
        "Нужен адрес сервера: хост и необязательный порт, без ссылки или пробелов." // i18n-ignore: internal PROFILE_ERRORS lookup key
            .to_string()
    };
    if address.is_empty()
        || address
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '@' | '%' | ';'))
    {
        return Err(invalid());
    }
    let url = url::Url::parse(&format!("minecraft://{address}")).map_err(|_| invalid())?;
    if url.port() == Some(0) {
        return Err(invalid());
    }
    let host = url.host_str().ok_or_else(invalid)?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(ip.to_string());
    }
    if host.len() > 253
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || !label.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !label.ends_with(|c: char| c.is_ascii_alphanumeric())
                || !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
    {
        return Err(invalid());
    }
    Ok(host)
}

/// Platform-appropriate default game directory. A dev build keeps its own, so a developer's
/// player installation is never touched by an experiment.
fn default_game_dir() -> String {
    if let Some(dir) = crate::dev::game_dir_override() {
        return dir;
    }
    let name = if crate::dev::is_dev_build() {
        "BlockField-Dev"
    } else {
        "BlockField"
    };
    if let Some(base) = directories::BaseDirs::new() {
        base.data_dir().join(name).to_string_lossy().to_string()
    } else {
        // Fallback for edge cases
        String::from("./BlockField")
    }
}

/// Path to the launcher config file inside the app data directory.
pub fn config_path(app_data_dir: &Path) -> PathBuf {
    // Dev and production builds share the app data directory; separate files keep their
    // settings (game directory above all) apart.
    if crate::dev::is_dev_build() {
        return app_data_dir.join(crate::dev::CONFIG_FILE);
    }
    app_data_dir.join("launcher-config.json")
}

/// Load the launcher config from disk, or return defaults.
pub fn load_config(app_data_dir: &Path) -> LauncherConfig {
    let path = config_path(app_data_dir);
    let mut config: LauncherConfig = match std::fs::read(&path) {
        Ok(json) => serde_json::from_slice(&json).unwrap_or_else(|e| {
            log::warn!("Failed to parse launcher config, using defaults: {e}");
            if let Err(e) = crate::atomic_file::quarantine(&path) {
                log::warn!("Cannot keep a copy of the damaged launcher config: {e}");
            }
            LauncherConfig::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            log::info!("No existing launcher config, using defaults");
            LauncherConfig::default()
        }
        Err(e) => {
            log::warn!("Cannot read launcher config, using defaults: {e}");
            LauncherConfig::default()
        }
    };
    if config.workshop_game_dir.is_empty() {
        config.workshop_game_dir = sibling_directory(&config.game_dir, "Workshop");
    }
    if config.test_game_dir.is_empty() {
        config.test_game_dir = sibling_directory(&config.game_dir, "Test");
    }
    if config.test_workshop_game_dir.is_empty() {
        config.test_workshop_game_dir = sibling_directory(&config.workshop_game_dir, "Test");
    }
    let saved = config.workshop_server.trim();
    if saved.is_empty()
        || LEGACY_WORKSHOP_SERVERS
            .iter()
            .any(|legacy| saved.eq_ignore_ascii_case(legacy))
    {
        config.workshop_server = default_workshop_server();
    }
    config
}

/// Save the launcher config to disk.
/// A stored Java path that is missing right now is kept; `save_settings` rejects new ones.
pub fn save_config(app_data_dir: &PathBuf, config: &LauncherConfig) -> Result<(), String> {
    config.validated_active()?;
    std::fs::create_dir_all(app_data_dir)
        .map_err(|e| format!("Failed to create app data dir: {e}"))?;
    let path = config_path(app_data_dir);
    let json = serde_json::to_string_pretty(config)
        .map_err(|e| format!("Failed to serialize config: {e}"))?;
    crate::atomic_file::write_private(&path, json.as_bytes())
        .map_err(|e| format!("Failed to write config: {e}"))?;
    log::info!("Launcher config saved to {}", path.display());
    Ok(())
}

pub fn validate_config(config: &LauncherConfig) -> Result<(), String> {
    let directories = config
        .game_dirs()
        .into_iter()
        .map(configured_directory)
        .collect::<Result<Vec<_>, _>>()?;
    let nested = directories.iter().enumerate().any(|(index, directory)| {
        directories
            .iter()
            .enumerate()
            .any(|(other, parent)| index != other && directory.starts_with(parent))
    });
    if nested {
        return Err(
            "Для игры, мастерской и теста нужны отдельные папки, без вложения одной в другую." // i18n-ignore: internal PROFILE_ERRORS lookup key
                .into(),
        );
    }
    if !config.workshop_server.trim().is_empty() {
        server_host(&config.workshop_server)?;
    }
    let active = config.active();
    validate_directory(&active.game_dir)?;
    validate_runtime(&active)
}

fn validate_directory(directory: &str) -> Result<PathBuf, String> {
    let game_dir = absolute_directory(directory)?;
    std::fs::create_dir_all(&game_dir)
        .map_err(|e| format!("Game directory cannot be created: {e}"))?;
    let probe = game_dir.join(".blockfield-write-test");
    std::fs::write(&probe, b"")
        .and_then(|_| std::fs::remove_file(&probe))
        .map_err(|e| format!("Game directory is not writable: {e}"))?;
    game_dir.canonicalize().map_err(|e| e.to_string())
}

fn absolute_directory(directory: &str) -> Result<PathBuf, String> {
    let game_dir = PathBuf::from(directory);
    if !game_dir.is_absolute() || game_dir.parent().is_none() {
        return Err(
            "Game directory must be a safe absolute path, not a filesystem root".to_string(),
        );
    }
    Ok(game_dir)
}

// Resolve existing symlinks without creating or write-probing the inactive installation.
fn configured_directory(directory: &str) -> Result<PathBuf, String> {
    let mut ancestor = absolute_directory(directory)?;
    let mut missing = Vec::new();
    loop {
        match ancestor.canonicalize() {
            Ok(mut path) => {
                for name in missing.into_iter().rev() {
                    path.push(name);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(&ancestor).is_ok() {
                    return Err(error.to_string());
                }
                missing.push(
                    ancestor
                        .file_name()
                        .ok_or_else(|| error.to_string())?
                        .to_owned(),
                );
                ancestor.pop();
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

pub fn valid_username(name: &str) -> bool {
    (3..=16).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn java_file_stamp(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime_ns, meta.len()))
}

fn verified_java_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, (u128, u64)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, (u128, u64)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn validate_runtime(config: &LauncherConfig) -> Result<(), String> {
    validate_ram(config.ram_mb, total_memory_mb())?;

    if !config.username.trim().is_empty() && !valid_username(config.username.trim()) {
        return Err("Username must be 3-16 characters: letters, digits or _".to_string());
    }

    if !config.java_path.trim().is_empty() {
        let path = Path::new(&config.java_path);
        if !path.is_file() {
            return Err("Selected Java executable does not exist".to_string());
        }
        let stamp = java_file_stamp(path);
        if let Some(stamp) = stamp {
            if verified_java_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(path)
                == Some(&stamp)
            {
                return Ok(());
            }
        }
        let output = crate::host_env::command(path)
            .arg("-version")
            .output()
            .map_err(|e| format!("Failed to run selected Java: {e}"))?;
        let version = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() || !(version.contains("\"17") || version.contains("\"21")) {
            return Err("Selected Java must be a working Java 17 or 21 runtime".to_string());
        }
        if let Some(stamp) = stamp {
            verified_java_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.to_path_buf(), stamp);
        }
    }
    Ok(())
}

pub fn max_ram_mb() -> u32 {
    max_ram_for_total(total_memory_mb())
}

/// Shipped 4 GiB default clamped to what this host allows.
fn default_ram_mb() -> u32 {
    default_ram_for_total(total_memory_mb())
}

/// Hardcoded default clamped to an explicit host total; pure so tests stay host-independent.
fn default_ram_for_total(total_mb: Option<u32>) -> u32 {
    4096.min(max_ram_for_total(total_mb))
}

/// Three quarters of physical RAM, never below the 2048 MB minimum.
fn max_ram_for_total(total_mb: Option<u32>) -> u32 {
    total_mb
        .map_or(32_768, |total| total.saturating_mul(3) / 4)
        .max(2_048)
}

/// Pure RAM check against an explicit host total so tests never read the host.
fn validate_ram(ram_mb: u32, total_mb: Option<u32>) -> Result<(), String> {
    let max_ram = max_ram_for_total(total_mb);
    if ram_mb < 2_048 || ram_mb > max_ram {
        return Err(format!("RAM must be between 2048 and {max_ram} MB"));
    }
    Ok(())
}

#[cfg(windows)]
fn total_memory_mb() -> Option<u32> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0)
        .then_some((status.ullTotalPhys / 1024 / 1024).min(u64::from(u32::MAX)) as u32)
}

#[cfg(not(windows))]
fn total_memory_mb() -> Option<u32> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = meminfo.lines().find_map(|line| {
        line.strip_prefix("MemTotal:")?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
    })?;
    Some((kb / 1024).min(u64::from(u32::MAX)) as u32)
}

fn presence_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_workshop_server_override_falls_back_to_default() {
        assert_eq!(
            default_workshop_server_from(Some(String::new()), None),
            DEFAULT_WORKSHOP_SERVER
        );
        assert_eq!(
            default_workshop_server_from(Some("   ".to_string()), None),
            DEFAULT_WORKSHOP_SERVER
        );
        assert_eq!(
            default_workshop_server_from(Some(String::new()), Some("")),
            DEFAULT_WORKSHOP_SERVER
        );
        assert_eq!(
            default_workshop_server_from(Some("custom.example:25566".to_string()), None),
            "custom.example:25566"
        );
        assert_eq!(
            default_workshop_server_from(None, Some("compiled.example:25565")),
            "compiled.example:25565"
        );
        assert_eq!(
            default_workshop_server_from(None, None),
            "raknet;workshop.blockfield.pro:25567"
        );
    }

    #[test]
    fn settings_stay_readable_for_launchers_with_the_check_toggle() {
        let mut value = serde_json::to_value(LauncherConfig::default()).unwrap();
        assert_eq!(value["autoUpdate"], true);
        value["autoUpdate"] = serde_json::json!(false);
        let config: LauncherConfig = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(config).unwrap()["autoUpdate"], true);
        value.as_object_mut().unwrap().remove("autoUpdate");
        assert!(serde_json::from_value::<LauncherConfig>(value).is_ok());
    }

    #[test]
    fn damaged_config_is_kept_aside_and_the_next_save_works() {
        let scratch = tempfile::tempdir().unwrap();
        let app_data = scratch.path().to_path_buf();
        let path = config_path(&app_data);
        for damaged in [&b"{\"ramMb\": 61"[..], &[0u8; 64][..]] {
            std::fs::write(&path, damaged).unwrap();
            let config = load_config(&app_data);
            assert_eq!(config.ram_mb, LauncherConfig::default().ram_mb);
            let kept = crate::atomic_file::corrupt_path(&path);
            assert_eq!(std::fs::read(kept).unwrap(), damaged);
            assert!(!path.exists());
            save_config(&app_data, &config).unwrap();
            assert_eq!(load_config(&app_data).game_dir, config.game_dir);
        }
    }

    #[test]
    fn older_settings_load_with_empty_commands() {
        let mut value = serde_json::to_value(LauncherConfig::default()).unwrap();
        value.as_object_mut().unwrap().remove("preLaunchCommand");
        value.as_object_mut().unwrap().remove("postExitCommand");
        value.as_object_mut().unwrap().remove("hideWhilePlaying");
        value["ramMb"] = serde_json::json!(6144);
        let config: LauncherConfig = serde_json::from_value(value).unwrap();
        assert!(config.pre_launch_command.is_empty());
        assert!(config.post_exit_command.is_empty());
        assert!(!config.hide_while_playing);
        assert!(!config.force_tcp);
        assert_eq!(config.ram_mb, 6144);
    }

    #[test]
    fn rejects_relative_root_and_unsafe_ram_settings() {
        let mut config = LauncherConfig {
            game_dir: ".".to_string(),
            ..LauncherConfig::default()
        };
        assert!(validate_config(&config).is_err());

        config.game_dir = std::env::temp_dir()
            .join(format!("blockfield-config-{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        config.workshop_game_dir = format!("{}-workshop", config.game_dir);
        config.ram_mb = 1;
        assert!(validate_config(&config).is_err());
        let _ = std::fs::remove_dir_all(&config.game_dir);
        let _ = std::fs::remove_dir_all(&config.workshop_game_dir);
    }

    #[test]
    fn legacy_game_files_and_account_stay_in_place() {
        let scratch = tempfile::tempdir().unwrap();
        let game = scratch.path().join("legacy-game");
        std::fs::create_dir_all(&game).unwrap();
        let options = game.join("options.txt");
        std::fs::write(&options, "key_key.attack:key.mouse.left\n").unwrap();
        let mut legacy = serde_json::to_value(LauncherConfig::default()).unwrap();
        for field in [
            "activeProfile",
            "workshopGameDir",
            "workshopJavaPath",
            "workshopServer",
        ] {
            legacy.as_object_mut().unwrap().remove(field);
        }
        legacy["gameDir"] = game.to_string_lossy().as_ref().into();
        legacy["accessToken"] = "fake-test-session".into();
        std::fs::write(config_path(scratch.path()), legacy.to_string()).unwrap();
        let mut config = load_config(scratch.path());
        assert_eq!(config.active_profile, ClientProfile::Game);
        assert_eq!(Path::new(&config.game_dir), game);
        assert_eq!(
            config.workshop_game_dir,
            sibling_directory(&config.game_dir, "Workshop")
        );
        assert_eq!(config.workshop_server, default_workshop_server());
        config.active_profile = ClientProfile::Workshop;
        let active = config.active();
        assert_eq!(active.game_dir, config.workshop_game_dir);
        assert_eq!(active.access_token, "fake-test-session");
        assert_eq!(Path::new(&config.game_dir), game);
        assert_eq!(
            std::fs::read_to_string(options).unwrap(),
            "key_key.attack:key.mouse.left\n"
        );
        assert!(!Path::new(&active.game_dir).exists());
    }

    #[test]
    fn profile_paths_java_and_bridge_are_independent() {
        let mut config = LauncherConfig::default();
        let game = config.game_dir.clone();
        config.active_profile = ClientProfile::Workshop;
        config.set_active_paths("workshop-directory".into(), "workshop-java".into());
        assert_eq!(config.game_dir, game);
        assert_eq!(config.active().java_path, "workshop-java");
        let app_data = Path::new("app-data");
        assert_eq!(config.bridge_dir(app_data), app_data.join("workshop"));
        let round_trip: LauncherConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(round_trip.active_profile, ClientProfile::Workshop);
        config.active_profile = ClientProfile::Game;
        assert_eq!(config.active().game_dir, game);
        assert_eq!(config.bridge_dir(app_data), app_data);
    }

    #[test]
    fn test_profiles_keep_their_own_paths_and_the_server_of_their_pack() {
        let mut config = LauncherConfig {
            game_dir: "/games/blockfield".into(),
            workshop_game_dir: String::new(),
            test_game_dir: String::new(),
            test_workshop_game_dir: String::new(),
            java_path: "/java/main".into(),
            ..LauncherConfig::default()
        };
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(
            config_path(scratch.path()),
            serde_json::to_string(&config).unwrap(),
        )
        .unwrap();
        config = load_config(scratch.path());
        for (profile, directory) in [
            (ClientProfile::Game, "blockfield"),
            (ClientProfile::Workshop, "blockfield-Workshop"),
            (ClientProfile::TestGame, "blockfield-Test"),
            (ClientProfile::TestWorkshop, "blockfield-Workshop-Test"),
        ] {
            config.active_profile = profile;
            let active = config.active();
            assert_eq!(Path::new(&active.game_dir).file_name().unwrap(), directory);
            assert_eq!(
                active.active().game_dir,
                active.game_dir,
                "a snapshot of a snapshot stays in place"
            );
        }
        config.set_active_java("/java/test".into());
        assert_eq!(config.active().java_path, "/java/test");
        assert_eq!(config.java_path, "/java/main");
        assert_eq!(
            config.target("raknet;workshop-test.example:25577").unwrap(),
            Some("raknet;workshop-test.example:25577".into())
        );
        config.test_workshop_game_dir = config.test_game_dir.clone();
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn profile_directories_cannot_overlap_or_alias() {
        let scratch = tempfile::tempdir().unwrap();
        let game = scratch.path().join("game");
        let mut config = LauncherConfig {
            game_dir: game.to_string_lossy().into_owned(),
            workshop_game_dir: game.to_string_lossy().into_owned(),
            ..LauncherConfig::default()
        };
        assert!(validate_config(&config).is_err());
        config.workshop_game_dir = game.join("inside").to_string_lossy().into_owned();
        assert!(validate_config(&config).is_err());
        #[cfg(unix)]
        {
            std::fs::create_dir_all(&game).unwrap();
            let alias = scratch.path().join("alias");
            std::os::unix::fs::symlink(&game, &alias).unwrap();
            config.workshop_game_dir = alias.to_string_lossy().into_owned();
            assert!(validate_config(&config).is_err());
        }
        config.workshop_game_dir = scratch
            .path()
            .join("workshop")
            .to_string_lossy()
            .into_owned();
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn deleted_java_runtime_does_not_block_operations() {
        let scratch = tempfile::tempdir().unwrap();
        let missing = scratch.path().join("java").join("bin").join("java");
        let config = LauncherConfig {
            game_dir: scratch.path().join("game").to_string_lossy().into_owned(),
            workshop_game_dir: scratch
                .path()
                .join("workshop")
                .to_string_lossy()
                .into_owned(),
            java_path: missing.to_string_lossy().into_owned(),
            ..LauncherConfig::default()
        };
        assert!(validate_config(&config).is_err());
        assert!(config.validated_active().unwrap().java_path.is_empty());
        // Saving and reloading keeps the path for when the runtime comes back.
        let app_data = scratch.path().join("app");
        save_config(&app_data, &config).unwrap();
        assert_eq!(load_config(&app_data).java_path, config.java_path);
    }

    #[test]
    fn validating_one_profile_does_not_create_the_other_installation() {
        let scratch = tempfile::tempdir().unwrap();
        let game = scratch.path().join("game");
        let workshop = scratch.path().join("not-created").join("workshop");
        let mut config = LauncherConfig {
            game_dir: game.to_string_lossy().into_owned(),
            workshop_game_dir: workshop.to_string_lossy().into_owned(),
            ..LauncherConfig::default()
        };
        validate_config(&config).unwrap();
        assert!(game.is_dir());
        assert!(!workshop.parent().unwrap().exists());
        config.active_profile = ClientProfile::Workshop;
        config.game_dir = scratch
            .path()
            .join("absent-game")
            .to_string_lossy()
            .into_owned();
        validate_config(&config).unwrap();
        assert!(workshop.is_dir());
        assert!(!Path::new(&config.game_dir).exists());
    }

    #[test]
    fn default_workshop_server_migrates_empty_persisted_value_and_preserves_custom() {
        let scratch = tempfile::tempdir().unwrap();
        let mut empty_config = serde_json::to_value(LauncherConfig::default()).unwrap();
        empty_config["workshopServer"] = "".into();
        std::fs::write(config_path(scratch.path()), empty_config.to_string()).unwrap();
        let loaded = load_config(scratch.path());
        assert_eq!(loaded.workshop_server, default_workshop_server());

        let mut custom_config = serde_json::to_value(LauncherConfig::default()).unwrap();
        custom_config["workshopServer"] = "custom.example:25565".into();
        std::fs::write(config_path(scratch.path()), custom_config.to_string()).unwrap();
        let loaded_custom = load_config(scratch.path());
        assert_eq!(loaded_custom.workshop_server, "custom.example:25565");
    }

    #[test]
    fn legacy_tcp_workshop_default_migrates_to_raknet_and_preserves_custom() {
        let scratch = tempfile::tempdir().unwrap();
        let load = |value: &str| {
            let mut config = serde_json::to_value(LauncherConfig::default()).unwrap();
            config["workshopServer"] = value.into();
            std::fs::write(config_path(scratch.path()), config.to_string()).unwrap();
            load_config(scratch.path()).workshop_server
        };
        for legacy in [
            "workshop.blockfield.pro:25565",
            "  WORKSHOP.Blockfield.PRO:25565 ",
            "raknet;workshop.blockfield.pro:25566",
        ] {
            assert_eq!(load(legacy), default_workshop_server());
        }
        for custom in [
            "workshop.blockfield.pro:25570",
            "workshop.blockfield.pro",
            "raknet;workshop.blockfield.pro:25568",
            "other.example:25565",
        ] {
            assert_eq!(load(custom), custom);
        }
    }

    #[test]
    fn workshop_requires_a_distinct_valid_handshake_host() {
        let mut config = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            workshop_server: String::new(),
            ..LauncherConfig::default()
        };
        assert!(config.target("raknet;game.example:25566").is_err());
        for address in ["GAME.example.:25570", "raknet;game.example:25566"] {
            config.workshop_server = address.into();
            assert!(config.target("game.example:25565").is_err());
        }
        config.workshop_server = "raknet;workshop.example:25566".into();
        assert_eq!(
            config.target("game.example:25565").unwrap().as_deref(),
            Some("raknet;workshop.example:25566")
        );
        for address in [
            "https://workshop.example",
            "a b:25565",
            "user@host",
            "host:0",
            "host:65536",
            "host?query",
            "host#fragment",
            "host..",
            "-host.example",
            "host_.example",
        ] {
            assert!(server_host(address).is_err(), "{address}");
        }
        assert_eq!(server_host("raknet;[::1]:25566").unwrap(), "::1");
        config.workshop_server = "[0:0:0:0:0:0:0:1]:25566".into();
        assert!(config.target("raknet;[::1]:25565").is_err());
        config.active_profile = ClientProfile::Game;
        assert_eq!(
            config
                .target("raknet;game.example:25566")
                .unwrap()
                .as_deref(),
            Some("raknet;game.example:25566")
        );
    }

    #[test]
    fn workshop_target_without_game_host_uses_configured_address_offline() {
        // Offline (or never-checked) launch: no Game host to compare against,
        // so the configured Workshop address is used without a network fetch.
        let config = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            workshop_server: DEFAULT_WORKSHOP_SERVER.into(),
            ..LauncherConfig::default()
        };
        assert_eq!(
            config.target("").unwrap().as_deref(),
            Some(DEFAULT_WORKSHOP_SERVER)
        );
        // A custom address may be the Game host; without a known Game host it
        // must not bypass the distinct-host check.
        let custom = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            workshop_server: "raknet;play.example:25567".into(),
            ..LauncherConfig::default()
        };
        assert!(custom.target("").is_err());
        // Same host, Game port: must not pass as the built-in address.
        let same_host = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            workshop_server: "raknet;WORKSHOP.blockfield.pro.:25566".into(),
            ..LauncherConfig::default()
        };
        assert!(same_host.target("").is_err());
        // Empty Workshop address still refuses with the same message as online.
        let empty = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            workshop_server: "  ".into(),
            ..LauncherConfig::default()
        };
        assert_eq!(
            empty.target("").unwrap_err(),
            "Укажите адрес мастерской в настройках выбранного профиля."
        );
    }

    #[test]
    fn workshop_status_probe_accepts_the_workshop_packs_own_server() {
        // launcher#155: server_status feeds the ACTIVE pack's server into
        // target(). Once the cache holds the Workshop pack, that address is
        // this host by design — the status probe resolves it while the
        // launch-time Game-host cross-check in target() stays intact.
        let config = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            ..LauncherConfig::default()
        };
        let workshop_pack_server = "raknet;workshop.blockfield.pro:25567";
        assert!(config.target(workshop_pack_server).is_err());
        assert_eq!(
            config.workshop_probe_target().unwrap(),
            config.workshop_server.trim()
        );
        // An unset or malformed Workshop address still refuses the probe.
        let mut config = config;
        config.workshop_server = "  ".into();
        assert!(config.workshop_probe_target().is_err());
        config.workshop_server = "not a host!!".into();
        assert!(config.workshop_probe_target().is_err());
    }

    #[test]
    fn ram_bounds_follow_explicit_host_totals() {
        assert_eq!(max_ram_for_total(None), 32_768);
        assert_eq!(max_ram_for_total(Some(16_384)), 12_288);
        // 4 GiB host: three quarters of 4096 MB.
        assert_eq!(max_ram_for_total(Some(4096)), 3072);
        // Below ~2.7 GiB the 2048 MB minimum still leaves one valid choice.
        assert_eq!(max_ram_for_total(Some(2048)), 2048);
        assert_eq!(max_ram_for_total(Some(1024)), 2048);
        assert_eq!(default_ram_for_total(Some(4096)), 3072);
        assert_eq!(default_ram_for_total(Some(2048)), 2048);
        assert_eq!(default_ram_for_total(None), 4096);
    }

    #[test]
    fn default_ram_validates_on_small_hosts() {
        // A fresh install on a 4 GiB host defaults to 3072 MB and saves cleanly.
        validate_ram(default_ram_for_total(Some(4096)), Some(4096)).unwrap();
        assert!(validate_ram(4096, Some(4096)).is_err());
        // On a 2 GiB host the minimum itself is accepted.
        validate_ram(2048, Some(2048)).unwrap();
        assert!(validate_ram(2047, Some(2048)).is_err());
        assert!(validate_ram(1024, Some(1024)).is_err());
    }

    #[test]
    fn default_config_passes_full_validation() {
        let scratch = tempfile::tempdir().unwrap();
        let config = LauncherConfig {
            game_dir: scratch.path().join("game").to_string_lossy().into_owned(),
            workshop_game_dir: scratch
                .path()
                .join("workshop")
                .to_string_lossy()
                .into_owned(),
            ..LauncherConfig::default()
        };
        validate_config(&config).unwrap();
        assert!((2048..=max_ram_mb()).contains(&config.ram_mb));
    }

    #[cfg(unix)]
    #[test]
    fn validate_runtime_caches_java_check_and_invalidates_on_change() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("invocations");
        let java_bin = dir.path().join("fake-java");
        let write_script = |version_line: &str| {
            let script = format!(
                "#!/bin/sh\nprintf x >> \"{}\"\necho '{}' >&2\n",
                count_file.display(),
                version_line
            );
            std::fs::write(&java_bin, script).unwrap();
            std::fs::set_permissions(&java_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        write_script("openjdk version \"21.0.5\" 2024-10-15");
        let config = LauncherConfig {
            java_path: java_bin.to_string_lossy().into_owned(),
            ..LauncherConfig::default()
        };
        validate_runtime(&config).unwrap();
        validate_runtime(&config).unwrap();
        assert_eq!(
            std::fs::read(&count_file).unwrap().len(),
            1,
            "second validation of unchanged Java binary must hit cache"
        );

        // Replacing the binary with an unsupported version invalidates the cache.
        write_script("java version \"1.8.0_401\"");
        std::fs::File::options()
            .write(true)
            .open(&java_bin)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        assert!(validate_runtime(&config).is_err());
        assert_eq!(std::fs::read(&count_file).unwrap().len(), 2);
    }
}
