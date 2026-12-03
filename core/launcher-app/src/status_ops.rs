//! Small read-only operations (phase 2): server status, stats, game status,
//! external URL opening and dev status. Bodies moved unchanged from
//! `src-tauri/src/commands.rs`; the Tauri adapter keeps thin wrappers with
//! identical signatures, error strings and serde shapes.

use crate::ops::pack_check::pack_base_url_for;
use crate::LauncherAppState;
use launcher_core::config::{ClientProfile, LauncherConfig};
use launcher_core::dev::{self, DevStatus};
use launcher_core::game::GameStatus;
use launcher_net::pack::{self, LauncherInfo, ServerRoute};
use launcher_net::routes::{self, RouteProbe, RouteState};
use launcher_net::status::{self, ServerStatus};
use std::collections::BTreeMap;
use std::path::Path;

pub type StatsQuery = BTreeMap<String, String>;

/// Resolve the active route without network I/O from explicit config or a fresh 24h auto fallback.
pub fn active_route_for(
    config: &LauncherConfig,
    pack: Option<&LauncherInfo>,
    app_data_dir: &Path,
) -> Option<ServerRoute> {
    let routes = pack?.effective_routes();
    let state = routes::is_auto(&config.server_route).then(|| RouteState::load(app_data_dir));
    let remembered = state
        .as_ref()
        .and_then(|s| s.fresh_route(routes::now_secs()));
    routes::resolve_route(&routes, &config.server_route, remembered)
}

/// Active Drasl base URL for the current route (or pack default; RU fallback when remembered offline).
pub async fn active_skins_base(state: &LauncherAppState) -> Option<String> {
    let config = state.config.read().await.clone();
    let pack = state.pack.read().await.clone();
    if let Some(info) = pack.as_ref().map(|p| &p.info) {
        if let Some(skins) =
            active_route_for(&config, Some(info), &state.app_data_dir).and_then(|route| route.skins)
        {
            return Some(skins);
        }
        return info.skins.clone();
    }
    let route_id = if !routes::is_auto(&config.server_route) {
        Some(config.server_route.trim().to_ascii_lowercase())
    } else {
        RouteState::load(&state.app_data_dir)
            .fresh_route(routes::now_secs())
            .map(str::to_ascii_lowercase)
    };
    if route_id.as_deref() == Some("ru") {
        return Some(routes::RU_SKINS_FALLBACK.to_string());
    }
    None
}

async fn load_routes_for_active_profile(
    state: &LauncherAppState,
    pack_base: &str,
) -> Result<(Vec<ServerRoute>, String, ClientProfile), String> {
    let config = state.config.read().await.clone();
    let base = pack_base_url_for(config.active_profile).unwrap_or_else(|_| pack_base.to_string());
    let info = match state
        .pack
        .read()
        .await
        .as_ref()
        .filter(|pack| pack.profile == config.active_profile)
    {
        Some(pack) => pack.info.clone(),
        None => pack::fetch_launcher_info(&base).await?,
    };
    Ok((info.effective_routes(), base, config.active_profile))
}

/// Probe all routes from `launcher.json` concurrently and return live latencies + selected route.
pub async fn probe_routes(
    state: &LauncherAppState,
    pack_base: &str,
) -> Result<(Vec<RouteProbe>, Option<ServerRoute>), String> {
    let config = state.config.read().await.clone();
    let (routes, _, _) = load_routes_for_active_profile(state, pack_base).await?;
    let probes = routes::probe_routes(routes.clone()).await;
    let selected = if routes::is_auto(&config.server_route) {
        let chosen = routes::choose_auto_route(&probes);
        if let Some(probe) = chosen {
            if probe.online {
                if routes::is_fallback_route(&routes, &probe.id) {
                    let _ =
                        RouteState::remember(&state.app_data_dir, &probe.id, routes::now_secs());
                } else {
                    RouteState::clear(&state.app_data_dir);
                }
            }
        }
        chosen.map(RouteProbe::to_route)
    } else {
        routes::resolve_route(&routes, &config.server_route, None)
    };
    Ok((probes, selected))
}

#[derive(Debug)]
struct ResolvedProbe {
    host: String,
    port: u16,
    base: String,
    profile: ClientProfile,
    route_label: Option<String>,
    routes: Vec<ServerRoute>,
    auto_mode: bool,
}

async fn resolve_probe_target(
    state: &LauncherAppState,
    pack_base: &str,
) -> Result<ResolvedProbe, String> {
    let config = state.config.read().await.clone();
    // Profile-aware pack base (coordination#40): the Workshop profile reads its
    // second pack URL; the passed base stays as fallback when it is unset.
    let base = pack_base_url_for(config.active_profile).unwrap_or_else(|_| pack_base.to_string());
    let cached_info = state
        .pack
        .read()
        .await
        .as_ref()
        .filter(|pack| pack.profile == config.active_profile)
        .map(|pack| pack.info.clone());
    let auto_mode = routes::is_auto(&config.server_route);
    // The Workshop pack's own server is its host by design, so the
    // Game-host cross-check in target() would refuse the probe as soon as
    // the pack cache refreshes (card flips to unavailable, #155). Status
    // is a read-only probe of the configured address; the cross-check
    // stays a launch-time guard.
    let (target, route_label, routes) = match config.active_profile {
        ClientProfile::Workshop => {
            if config.is_default_workshop_server() {
                if let Some(info) = cached_info.as_ref() {
                    let routes = info.effective_routes();
                    if let Some(route) = active_route_for(&config, Some(info), &state.app_data_dir)
                    {
                        let label = (routes.len() > 1).then(|| route.label.clone());
                        (route.server, label, routes)
                    } else {
                        (config.workshop_probe_target()?, None, routes)
                    }
                } else {
                    (config.workshop_probe_target()?, None, Vec::new())
                }
            } else {
                (config.workshop_probe_target()?, None, Vec::new())
            }
        }
        ClientProfile::Game => {
            let info = match cached_info {
                Some(info) => info,
                None => pack::fetch_launcher_info(&base).await?,
            };
            let routes = info.effective_routes();
            let chosen = active_route_for(&config, Some(&info), &state.app_data_dir);
            let game_target = chosen
                .as_ref()
                .map(|r| r.server.clone())
                .unwrap_or_else(|| info.server.clone());
            let label = chosen.filter(|_| routes.len() > 1).map(|r| r.label);
            let target = config
                .target(&game_target)?
                .ok_or("Адрес игрового сервера не настроен.")?;
            (target, label, routes)
        }
    };
    let (host, port) = status::split_host_port(&target);
    Ok(ResolvedProbe {
        host,
        port,
        base,
        profile: config.active_profile,
        route_label,
        routes,
        auto_mode,
    })
}

/// Lightweight TCP SLP probe without `/api/rooms` or IP geolocation lookups.
pub async fn server_ping(
    state: &LauncherAppState,
    pack_base: &str,
) -> Result<ServerStatus, String> {
    let resolved = resolve_probe_target(state, pack_base).await?;
    let host = resolved.host;
    let port = resolved.port;
    tokio::task::spawn_blocking(move || status::ping(&host, port))
        .await
        .map_err(|e| format!("status task failed: {e}"))
}

pub async fn server_status(
    state: &LauncherAppState,
    pack_base: &str,
) -> Result<ServerStatus, String> {
    let resolved = resolve_probe_target(state, pack_base).await?;
    let ping_host = resolved.host.clone();
    let port = resolved.port;
    let base = resolved.base.clone();
    let active_profile = resolved.profile;
    let (status, (region_code, location_name), rooms) = tokio::join!(
        tokio::task::spawn_blocking(move || status::ping(&ping_host, port)),
        status::locate(&resolved.host, port),
        async {
            if active_profile == ClientProfile::Game
                && !pack::default_health().is_cooled_down(&base)
            {
                status::fetch_rooms(&base).await
            } else {
                None
            }
        },
    );
    let mut status = status.map_err(|e| format!("status task failed: {e}"))?;
    let mut route_label = resolved.route_label;
    let mut region_code = region_code;
    let mut location_name = location_name;
    // In Auto mode, when the current route is unreachable and alternatives exist,
    // probe all routes concurrently and remember a working fallback for 24 hours.
    if !status.online && resolved.auto_mode && resolved.routes.len() > 1 {
        let probes = routes::probe_routes(resolved.routes.clone()).await;
        if let Some(winner) = routes::choose_auto_route(&probes).filter(|p| p.online) {
            let (win_host, win_port) = status::split_host_port(&winner.server);
            if win_host != resolved.host || win_port != port {
                if routes::is_fallback_route(&resolved.routes, &winner.id) {
                    let _ =
                        RouteState::remember(&state.app_data_dir, &winner.id, routes::now_secs());
                } else {
                    RouteState::clear(&state.app_data_dir);
                }
                let ping_win_host = win_host.clone();
                let (win_status, (win_region, win_location)) = tokio::join!(
                    tokio::task::spawn_blocking(move || status::ping(&ping_win_host, win_port)),
                    status::locate(&win_host, win_port),
                );
                if let Ok(win_status) = win_status {
                    status = win_status;
                    region_code = win_region;
                    location_name = win_location;
                    route_label = Some(winner.label.clone());
                }
            }
        }
    }
    if let Some((available, rooms, maintenance)) = rooms {
        status.game_available = Some(available);
        status.rooms = Some(rooms);
        status.maintenance = maintenance;
    }
    status.region_code = route_label.unwrap_or(region_code);
    status.location_name = location_name;
    Ok(status)
}

pub async fn stats_leaderboard(query: &StatsQuery) -> Result<Option<serde_json::Value>, String> {
    status::fetch_stats(status::STATS_API_URL, "leaderboard", query).await
}

pub async fn stats_seasons() -> Result<Option<serde_json::Value>, String> {
    status::fetch_stats(status::STATS_API_URL, "seasons", &StatsQuery::new()).await
}

pub async fn stats_player(
    uuid: &str,
    query: &StatsQuery,
) -> Result<Option<serde_json::Value>, String> {
    status::fetch_stats(status::STATS_API_URL, &format!("players/{uuid}"), query).await
}

pub async fn launcher_content(base: &str) -> Option<serde_json::Value> {
    status::fetch_content(base).await
}

pub fn game_status(state: &LauncherAppState) -> GameStatus {
    state.game.snapshot()
}

/// Pure allowlist check split out so it is testable without spawning a browser.
/// Only plain https links are accepted — never a local path, a `file:`/
/// `javascript:` URL or an option. The URL can come from remote launcher content.
pub fn validate_open_url(url: &str) -> Result<(), String> {
    // Case-sensitive: `HTTPS://` must stay refused and `Url` would lowercase it.
    if !url.starts_with("https://") || url.contains(char::is_whitespace) {
        return Err(format!("Refusing to open {url}"));
    }
    let parsed = url::Url::parse(url).map_err(|_| format!("Refusing to open {url}"))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(format!("Refusing to open {url}"));
    }
    Ok(())
}

/// Windows launcher argv without a shell: the URL is one item, never parsed by cmd.exe.
#[cfg(any(windows, test))]
fn windows_open_argv(url: &str) -> (&'static str, [&'static str; 1], &str) {
    ("rundll32", ["url.dll,FileProtocolHandler"], url)
}

#[cfg(windows)]
fn open_url_command(url: &str) -> std::process::Command {
    let (program, fixed, url) = windows_open_argv(url);
    let mut command = launcher_core::host_env::command(program);
    command.args(fixed);
    command.arg(url);
    command
}

#[cfg(not(windows))]
fn open_url_command(url: &str) -> std::process::Command {
    let mut command = launcher_core::host_env::command("xdg-open");
    command.arg(url);
    command
}

pub fn open_url(url: &str) -> Result<(), String> {
    validate_open_url(url)?;
    let mut command = open_url_command(url);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Cannot open link: {e}"))
}

/// Pure site player-profile URL builder: dashed lowercase UUID only (PR #177).
pub fn player_profile_url(uuid: &str) -> Result<String, String> {
    let uuid = uuid.to_lowercase();
    if !status::valid_player_uuid(&uuid) {
        return Err(format!("Refusing to open profile for {uuid}"));
    }
    Ok(format!("https://blockfield.pro/players/{uuid}"))
}

/// Leaderboard rows and self card open exactly the site player page — no other URL shape passes.
pub fn open_player_profile(uuid: &str) -> Result<(), String> {
    let url = player_profile_url(uuid)?;
    open_url(&url)
}

/// Dev-build overrides in effect, so the developer can see what the launcher will actually do.
/// Always `None` in a production build.
pub fn dev_status(pack_base: &str) -> Option<DevStatus> {
    dev::status(pack_base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_net::download::{noop_guard_sink, Downloader};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::{Mutex, RwLock};

    fn test_state() -> LauncherAppState {
        let downloader = Arc::new(Downloader::new(
            Arc::new(|_| {}),
            Arc::new(|_, _| {}),
            noop_guard_sink(),
        ));
        LauncherAppState {
            cancel_flag: downloader.cancel_flag.clone(),
            downloader,
            pack: RwLock::new(None),
            config: RwLock::new(launcher_core::config::LauncherConfig::default()),
            app_data_dir: PathBuf::from("/tmp/blockfield-launcher-app-test"),
            game: Arc::new(launcher_core::game::GameState::new(|_| {})),
            operation: Mutex::new(()),
            events: Arc::new(|_| {}),
        }
    }

    #[test]
    fn open_url_allowlist_accepts_plain_https_links() {
        for url in [
            "https://blockfield.example/play",
            "https://example.com/?a=1&b=2",
        ] {
            assert!(validate_open_url(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn open_url_allowlist_rejects_anything_else() {
        for url in [
            "http://example.com/",
            "HTTPS://example.com/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://example.com/has space",
            "https://example.com/has\ttab",
            "--help",
            "",
        ] {
            let err = validate_open_url(url).unwrap_err();
            assert_eq!(err, format!("Refusing to open {url}"), "{url:?}");
        }
    }

    #[test]
    fn open_url_allowlist_rejects_hostless_https() {
        for url in ["https://", "https://?x=1", "https://#frag"] {
            assert!(validate_open_url(url).is_err(), "{url:?}");
        }
    }

    #[test]
    fn open_url_shell_metachars_never_reach_a_shell() {
        let evil = "https://example.com/redir?a=1&b=2\"|^evil";
        validate_open_url(evil).unwrap();
        // Windows argv is exact even on Linux: no cmd.exe, no /C, URL is one item.
        let (program, fixed, url) = windows_open_argv(evil);
        assert_eq!(program, "rundll32");
        assert_eq!(fixed, ["url.dll,FileProtocolHandler"]);
        assert_eq!(url, evil);
        // Native command argv is exact too: one program, URL as a single arg.
        let command = open_url_command(evil);
        let args: Vec<_> = command.get_args().collect();
        #[cfg(windows)]
        {
            assert_eq!(command.get_program(), std::ffi::OsStr::new("rundll32"));
            assert_eq!(args, ["url.dll,FileProtocolHandler", evil]);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(command.get_program(), std::ffi::OsStr::new("xdg-open"));
            assert_eq!(args, [std::ffi::OsStr::new(evil)]);
        }
    }

    #[test]
    fn game_status_snapshot_matches_todays_shape() {
        let state = test_state();
        assert_eq!(
            serde_json::to_value(game_status(&state)).unwrap(),
            serde_json::json!({"phase": "idle", "revision": 0})
        );
    }

    #[test]
    fn player_profile_url_accepts_only_dashed_uuids_and_lowercases() {
        assert_eq!(
            player_profile_url("F3E1B9A6-2270-3DEE-8782-B7CDD8519EFE").unwrap(),
            "https://blockfield.pro/players/f3e1b9a6-2270-3dee-8782-b7cdd8519efe"
        );
        for bad in [
            "",
            "NetherG",
            "f3e1b9a6_2270_3dee_8782_b7cdd8519efe",
            "f3e1b9a622703dee8782b7cdd8519efe",
            "https://blockfield.pro/players/f3e1b9a6-2270-3dee-8782-b7cdd8519efe",
            "../admin",
        ] {
            assert!(player_profile_url(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn stats_reject_invalid_requests_without_network() {
        // Bad player UUID segment.
        let err = stats_player("not-a-uuid", &StatsQuery::new())
            .await
            .unwrap_err();
        assert_eq!(err, "Invalid stats request: players/not-a-uuid");
        // Unknown query key.
        let mut query = StatsQuery::new();
        query.insert("evil".to_string(), "1".to_string());
        let err = stats_leaderboard(&query).await.unwrap_err();
        assert_eq!(err, "Invalid stats request: leaderboard");
    }

    #[tokio::test]
    async fn game_probe_target_ignores_cached_workshop_pack() {
        let state = test_state();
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
                routes: Vec::new(),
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
        // With an invalid pack base, falling through the stale Workshop pack
        // must fail instead of returning `workshop.blockfield.pro:25565`.
        let err = resolve_probe_target(&state, "http://127.0.0.1:1")
            .await
            .unwrap_err();
        assert!(!err.contains("workshop.blockfield.pro"));

        // Matching Game pack is still reused without network.
        *state.pack.write().await = Some(crate::PackState {
            profile: ClientProfile::Game,
            info: launcher_net::pack::LauncherInfo {
                pack: String::new(),
                server: "play.blockfield.pro:25565".into(),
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
                routes: Vec::new(),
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
        let resolved = resolve_probe_target(&state, "http://127.0.0.1:1")
            .await
            .unwrap();
        assert_eq!(resolved.host, "play.blockfield.pro");
        assert_eq!(resolved.port, 25565);
        assert_eq!(resolved.profile, ClientProfile::Game);
    }
}
