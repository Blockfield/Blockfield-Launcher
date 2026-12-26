//! Game launch orchestration, moved unchanged from
//! `src-tauri/src/commands.rs` (phase 2, no behaviour change).
//!
//! Tauri-only inputs arrive computed: the wrapper passes `&LauncherAppState`
//! and `&PendingRoom` straight through, `launcher_version` from its own
//! `env!("CARGO_PKG_VERSION")` (a core crate would evaluate it to 0.0.0), and
//! the window as [`LaunchWindow`]. Session expiry goes through
//! [`crate::LauncherEvent::AccountExpired`] so the shell adapter maps it back
//! to today's exact `account://expired` emit. Step order matches
//! `commands.rs` exactly: gate -> begin -> config/identity/pack -> java
//! checks -> dependency ensure (incl. self-healing pack repair refusal and
//! loader-profile refresh) -> seed options -> args -> pre-launch hook
//! (warn-only) -> log files -> pending room read+filter -> bridge dir ->
//! room-request write/remove -> game-presence remove -> spawn with env ->
//! running.started -> pending clear-if-unchanged -> hide -> status -> exit
//! monitor thread (finishing, restore, post-exit hook, statuses).

use super::install::pack_phase_complete;
use super::java::{java_runtime_ready, resolved_java_path, system_java_available};
use super::pack_check::{
    fetch_pack, installed_pack, pack_base_url_for, recent_pack_for_launch, record_recent_pack,
};
use crate::rooms::PendingRoom;
use crate::{EventSink, GameIdentity, LauncherAppState, LauncherEvent, PackState};
use launcher_core::config::{ClientProfile, LauncherConfig};
use launcher_core::game::GameSession;
use launcher_core::standby::{available_memory_mb, GameSpec, StandbyGame};
use launcher_core::tr;
use launcher_net::pack::PackMeta;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn emit_status(
    events: &EventSink,
    phase: &'static str,
    message: impl Into<String>,
    cancelable: bool,
) {
    events(LauncherAppState::status_event(phase, message, cancelable));
}

/// Status sink for the core minecraft runtime: produces today's
/// `launcher://status` payload (`{"phase", "message", "cancelable"}`).
fn minecraft_status_sink(events: &EventSink) -> launcher_net::minecraft::StatusSink {
    let events = events.clone();
    std::sync::Arc::new(
        move |phase: &'static str, message: &str, cancelable: bool| {
            events(LauncherAppState::status_event(phase, message, cancelable));
        },
    )
}

/// The smallest window seam: `hide` runs exactly where `window.hide()` runs
/// today (only when `hide_while_playing`), `restore` runs in the exit thread
/// exactly where `restore_hidden_launcher` runs today. The shell passes a
/// no-op `hide` when there is no main window.
pub struct LaunchWindow {
    pub hide: Box<dyn FnOnce() + Send>,
    pub restore: Box<dyn FnOnce() + Send>,
}

/// Server defaults for a first launch. Minecraft fills in every other option itself and rewrites
/// the whole file on exit, so a partial file is enough. An existing file is the player's own
/// settings and is never touched — and the modpack cannot carry these, the pack host treats
/// options.txt as a private file.
pub fn seed_game_options(game_dir: &Path) -> std::io::Result<()> {
    let path = game_dir.join("options.txt");
    if path.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(game_dir)?;
    std::fs::write(
        path,
        format!(
            "fullscreen:true\nrenderDistance:20\nsimulationDistance:20\nlang:{}\n",
            launcher_core::i18n::current().game_code()
        ),
    )
}

/// The player picked a language in the launcher: the game follows it from the next start.
/// Only the `lang:` line changes; a missing file is seeded on first launch instead.
pub fn set_game_language(game_dir: &Path, code: &str) -> std::io::Result<()> {
    let path = game_dir.join("options.txt");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.starts_with("lang:"))
        .map(String::from)
        .collect();
    lines.push(format!("lang:{code}"));
    std::fs::write(path, lines.join("\n") + "\n")
}

/// Launch-time staleness verdict: Some PACK_STALE string when the installed pack
/// is positively older than the published manifest. Any client change (a new
/// mod JAR carrying a protocol bump included) changes the pack index hash,
/// so the hash comparison covers protocol updates without parsing them; the
/// server gate stays the protocol authority and only kicks as a last resort.
/// The UI routes this to the update screen, which installs the pack itself
/// before joining. Ports stale_pack_message from commands.rs (PR 73).
pub fn stale_pack_message(installed_hash: &str, meta: &PackMeta) -> Option<String> {
    (installed_hash != meta.index_hash).then(|| {
        format!(
            "PACK_STALE: installed pack is outdated (remote {}). Open Updates to install it, then launch again.",
            meta.version
        )
    })
}

async fn fresh_pack_state(profile: ClientProfile) -> Result<PackState, String> {
    let base = pack_base_url_for(profile)?;
    if let Some(recent) = recent_pack_for_launch(profile, &base) {
        return Ok(recent);
    }
    let (info, meta, resolved_pack_url) = fetch_pack(profile, &base).await?;
    let pack = PackState {
        profile,
        info,
        meta,
    };
    record_recent_pack(profile, base, pack.clone(), resolved_pack_url);
    Ok(pack)
}

/// Offline fallback after a failed manifest fetch: a cached pack checked for
/// the other profile must not verify the current game dir (a valid offline
/// install would be refused with PACK_REPAIR); use the uncached path instead.
fn offline_pack_for_launch(cached: Option<PackState>, active: ClientProfile) -> Option<PackState> {
    cached.filter(|pack| pack.profile == active)
}

/// Game-leg address for the Workshop launch guard in `target()`: the Game
/// pack manifest's server. Fail-open to "unknown" (empty): with no Game host
/// known, `target()` trusts only the built-in default Workshop address.
async fn game_leg_server() -> String {
    let base = match pack_base_url_for(ClientProfile::Game) {
        Ok(base) => base,
        Err(error) => {
            log::warn!("launch: Game pack URL unknown, Workshop guard has no Game host: {error}");
            return String::new();
        }
    };
    match launcher_net::pack::fetch_launcher_info(&base).await {
        Ok(info) => info.server,
        Err(error) => {
            log::warn!(
                "launch: Game manifest unreachable, Workshop guard has no Game host: {error}"
            );
            String::new()
        }
    }
}

/// Cross-check input for `LauncherConfig::target()` at launch: the Game leg
/// address, never the active pack's own server. The Workshop pack carries its
/// own server on the Workshop host by design, so feeding the active pack in
/// refuses every online Workshop launch (#57); the guard's real purpose is a
/// Game-leg comparison (a Game port change must not silently retarget the
/// Workshop profile).
fn launch_cross_check_server(
    profile: ClientProfile,
    pack_server: Option<&str>,
    game_leg_server: &str,
) -> String {
    match profile {
        ClientProfile::Workshop => game_leg_server.to_owned(),
        _ => pack_server.unwrap_or_default().to_owned(),
    }
}

/// TCP fallback is the Game profile's proxy route only: a custom/dev RakNet
/// target must never remap (its TCP port may serve another server), and a
/// Workshop target never falls back at all.
fn tcp_fallback_allowed(
    profile: ClientProfile,
    target: &str,
    game_server: &str,
    from_dev_override: bool,
) -> bool {
    !from_dev_override
        && profile == ClientProfile::Game
        && launcher_net::tcp_fallback::is_proxy_target(target, game_server)
}

/// Blocking pack hash check, designed for `spawn_blocking`: a corrupt pack
/// must not survive a launch, so the check runs off the async worker.
async fn pack_phase_done(app_data: PathBuf, game_dir: PathBuf, index_hash: String) -> bool {
    tokio::task::spawn_blocking(move || pack_phase_complete(&app_data, &game_dir, &index_hash))
        .await
        .unwrap_or(false)
}

async fn pack_files_valid_blocking(app_data: PathBuf, game_dir: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || {
        launcher_net::installed_files::pack_files_valid(&game_dir, &app_data)
    })
    .await
    .unwrap_or(false)
}

/// A same-size-corrupted pack must not survive a launch: refuse with a stable
/// prefix so the UI routes into the sync (which heals) instead of showing a
/// dead-end error.
async fn refuse_unverifiable_pack(
    app_data: &Path,
    game_dir: &Path,
    pack: &Option<PackState>,
) -> Result<(), String> {
    let verifiable = match pack {
        Some(pack) => {
            pack_phase_done(
                app_data.to_path_buf(),
                game_dir.to_path_buf(),
                pack.meta.index_hash.clone(),
            )
            .await
        }
        None => pack_files_valid_blocking(app_data.to_path_buf(), game_dir.to_path_buf()).await,
    };
    verifiable.then_some(()).ok_or_else(|| {
        "PACK_REPAIR: pack files changed or are missing. Open Updates to repair them, then launch again."
            .to_string()
    })
}

/// Play pressed while the pack was stale routes to Updates; the game must start
/// on its own once the sync finishes. A manual visit to Updates never arms the
/// intent, so plain updates stay on the done screen.
/// Ports shouldAutoLaunchAfterSync from auto-launch.ts (PR 73).
pub fn should_auto_launch_after_sync(
    phase: &str,
    play_triggered: bool,
    launching: bool,
    game_busy: bool,
) -> bool {
    if !play_triggered || launching || game_busy {
        return false;
    }
    phase == "complete" || phase == "uptodate"
}

/// Pre-computed results from the single concurrent pre-launch wave in
/// [`launch_game`], reused by [`launch_with_identity_prefetched`] whenever the
/// resolved pack, runtime versions, and server target match.
#[derive(Default)]
struct PrefetchedLaunch {
    game_leg: Option<String>,
    pack_files_valid: Option<bool>,
    runtime_plan: Option<launcher_net::minecraft::RuntimeDownloadPlan>,
    raknet_probe: Option<(String, u16, bool)>,
}

fn resolve_minecraft_and_loader(
    pack: Option<&PackState>,
    game_dir: &Path,
) -> (String, Option<String>) {
    let loader_version_id = pack
        .and_then(|p| {
            p.meta
                .loader
                .as_deref()
                .map(|loader| launcher_net::minecraft::loader_version_id(&p.meta.minecraft, loader))
        })
        .or_else(|| launcher_net::minecraft::find_loader_version_id(game_dir));
    let minecraft_version = pack
        .map(|p| p.meta.minecraft.clone())
        .or_else(|| {
            loader_version_id.as_ref().and_then(|id| {
                id.strip_prefix("fabric-loader-")?
                    .split_once('-')
                    .map(|(_, mc)| mc.to_string())
            })
        })
        .unwrap_or_else(|| {
            std::env::var("BLOCKFIELD_MINECRAFT_VERSION")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| option_env!("BLOCKFIELD_MINECRAFT_VERSION").map(String::from))
                .unwrap_or_else(|| "1.21.1".to_string())
        });
    (minecraft_version, loader_version_id)
}

fn speculative_raknet_endpoint(
    config: &LauncherConfig,
    pack: Option<&PackState>,
    app_data_dir: &Path,
) -> Option<(String, u16)> {
    if config.active_profile != ClientProfile::Game
        || config.force_tcp
        || launcher_core::dev::server_override().is_some()
    {
        return None;
    }
    let target = pack?.info.server.trim();
    if !tcp_fallback_allowed(ClientProfile::Game, target, target, false) {
        return None;
    }
    let (host, port) = launcher_net::tcp_fallback::raknet_endpoint(target)?;
    let fallback_state = launcher_net::tcp_fallback::FallbackState::load(app_data_dir);
    let now = launcher_net::tcp_fallback::now_secs();
    if fallback_state.is_fresh(&host, now) {
        return None;
    }
    Some((host, port))
}

/// Where the player is routed without asking the network: the forced or remembered TCP route,
/// otherwise the target itself.
fn known_route(config: &LauncherConfig, target: &str, app_data_dir: &Path) -> String {
    if config.force_tcp {
        return launcher_net::tcp_fallback::tcp_target_for(target)
            .unwrap_or_else(|| target.to_owned());
    }
    launcher_net::tcp_fallback::resolve_target(
        target,
        &launcher_net::tcp_fallback::FallbackState::load(app_data_dir),
        launcher_net::tcp_fallback::now_secs(),
    )
}

/// The process both a normal and a hidden start run; the server goes in through the environment,
/// so the hidden one can wait at the menu.
fn game_spec(
    java: &str,
    args: Vec<String>,
    pack: Option<&PackState>,
    bridge_dir: &Path,
    server: Option<&str>,
    game_dir: &Path,
) -> GameSpec {
    let mut env = vec![
        ("BLOCKFIELD_BRIDGE_DIR", bridge_dir.into()),
        ("BLOCKFIELD_SERVER", server.unwrap_or_default().into()),
    ];
    if let Some(base) = pack
        .filter(|pack| pack.profile.is_test())
        .and_then(|pack| pack.info.pack.strip_suffix("/pack.toml"))
    {
        env.push(("BLOCKFIELD_PACK_URL", base.into()));
    }
    GameSpec {
        java: java.to_owned(),
        args,
        env,
        game_dir: game_dir.to_path_buf(),
        pack_hash: installed_pack(game_dir).0,
    }
}

fn game_log(game_dir: &Path) -> Result<std::fs::File, String> {
    let log_dir = game_dir.join("logs");
    std::fs::create_dir_all(&log_dir).map_err(|e| format!("Cannot create log directory: {e}"))?;
    std::fs::File::create(log_dir.join("launcher-game.log"))
        .map_err(|e| format!("Cannot create game log: {e}"))
}

/// Memory left to the system on top of the game's own limit when it is loaded ahead of time.
const STANDBY_SPARE_MB: u64 = 2_048;

fn standby_fits(ram_mb: u32, available_mb: Option<u64>) -> bool {
    available_mb.is_some_and(|available| available >= u64::from(ram_mb) + STANDBY_SPARE_MB)
}

/// Loads the game hidden so the next Play only has to show it. Does nothing unless the player
/// turned it on and an ordinary start would need no downloads, repairs or commands first.
pub async fn start_ahead(state: &LauncherAppState, launcher_version: &str) -> Result<(), String> {
    let config = state.config.read().await.clone();
    if !config.start_ahead
        || config.active_profile != ClientProfile::Game
        || config.access_token.is_empty()
        || !config.pre_launch_command.trim().is_empty()
        || launcher_core::dev::freeze_pack()
        || launcher_core::dev::server_override().is_some()
        || state.game.is_busy()
        || state.game.has_standby()
        || !standby_fits(config.ram_mb, available_memory_mb())
    {
        return Ok(());
    }
    let config = config.validated_active()?;
    let Some(pack) = offline_pack_for_launch(state.pack.read().await.clone(), ClientProfile::Game)
    else {
        return Ok(());
    };
    let game_dir = PathBuf::from(&config.game_dir);
    if !pack_phase_done(
        state.app_data_dir.clone(),
        game_dir.clone(),
        pack.meta.index_hash.clone(),
    )
    .await
    {
        return Ok(());
    }
    let (minecraft, loader) = resolve_minecraft_and_loader(Some(&pack), &game_dir);
    if !launcher_net::minecraft::local_manifests_ready(&game_dir, &minecraft, loader.as_deref()) {
        return Ok(());
    }
    let plan =
        launcher_net::minecraft::plan_launch_dependencies(&game_dir, &minecraft, loader.as_deref())
            .await?;
    if plan.needs_downloads() {
        return Ok(());
    }
    let events = state.events.clone();
    let on_expired: launcher_net::account::SessionExpiredSink =
        Arc::new(move || events(LauncherEvent::AccountExpired));
    let identity = launcher_net::account::game_identity(
        &state.config,
        &state.app_data_dir,
        pack.info.skins.clone(),
        &on_expired,
    )
    .await?;
    let server = config
        .target(&pack.info.server)?
        .map(|target| known_route(&config, &target, &state.app_data_dir));
    let args = launcher_net::minecraft::build_launch_args_from_plan(
        &plan,
        config.ram_mb,
        &identity,
        None,
        launcher_version,
    )?;
    let bridge_dir = config.bridge_dir(&state.app_data_dir);
    std::fs::create_dir_all(&bridge_dir).map_err(|e| e.to_string())?;
    let spec = game_spec(
        &resolved_java_path(&config),
        args,
        Some(&pack),
        &bridge_dir,
        server.as_deref(),
        &game_dir,
    );
    let Ok(_operation) = state.begin_operation() else {
        return Ok(());
    };
    if state.game.is_busy() || state.game.has_standby() {
        return Ok(());
    }
    seed_game_options(&game_dir).map_err(|e| format!("Cannot write game options: {e}"))?;
    let game = StandbyGame::spawn(spec, game_log(&game_dir)?)
        .map_err(|e| format!("Cannot start the game ahead of time: {e}"))?;
    log::info!("Game started ahead of time");
    state.game.keep_standby(game);
    Ok(())
}

pub async fn launch_game(
    state: &LauncherAppState,
    pending: &PendingRoom,
    launcher_version: &str,
    window: LaunchWindow,
) -> Result<(), String> {
    let _operation = state.begin_operation()?;
    let running = state.game.begin()?;
    let config = state.config.read().await.validated_active()?;
    let cached_pack = state.pack.read().await.clone();
    let skins_base = cached_pack
        .as_ref()
        .and_then(|pack| pack.info.skins.clone());
    let events = state.events.clone();
    let on_expired: launcher_net::account::SessionExpiredSink =
        Arc::new(move || events(LauncherEvent::AccountExpired));
    let frozen = launcher_core::dev::freeze_pack();

    let game_dir_path = PathBuf::from(&config.game_dir);
    let spec_pack = offline_pack_for_launch(cached_pack.clone(), config.active_profile);

    // Run account validation, manifest freshness check, local pack/runtime
    // integrity scans, Workshop Game-leg check, and RakNet reachability probe
    // in a single concurrent wave so Play -> Java spawn pays ~1 RTT total.
    let identity_fut = launcher_net::account::game_identity(
        &state.config,
        &state.app_data_dir,
        skins_base,
        &on_expired,
    );
    let fresh_pack_fut = async {
        if frozen {
            None
        } else {
            Some(fresh_pack_state(config.active_profile).await)
        }
    };
    let game_leg_fut = async {
        if config.active_profile == ClientProfile::Workshop && !frozen {
            Some(game_leg_server().await)
        } else {
            None
        }
    };
    let pack_valid_fut = async {
        if frozen {
            return None;
        }
        let dir = game_dir_path.clone();
        let exists = tokio::task::spawn_blocking(move || dir.is_dir())
            .await
            .unwrap_or(false);
        if exists {
            Some(pack_files_valid_blocking(state.app_data_dir.clone(), game_dir_path.clone()).await)
        } else {
            None
        }
    };
    let runtime_plan_fut = async {
        let dir = game_dir_path.clone();
        let pack = spec_pack.clone();
        let ready = tokio::task::spawn_blocking(move || {
            let (mc, loader) = resolve_minecraft_and_loader(pack.as_ref(), &dir);
            launcher_net::minecraft::local_manifests_ready(&dir, &mc, loader.as_deref())
                .then_some((mc, loader))
        })
        .await
        .ok()
        .flatten();
        if let Some((mc, loader)) = ready {
            launcher_net::minecraft::plan_launch_dependencies(
                &game_dir_path,
                &mc,
                loader.as_deref(),
            )
            .await
            .ok()
        } else {
            None
        }
    };
    let raknet_fut = async {
        let cfg = config.clone();
        let pack = spec_pack.clone();
        let app_data = state.app_data_dir.clone();
        let endpoint = tokio::task::spawn_blocking(move || {
            speculative_raknet_endpoint(&cfg, pack.as_ref(), &app_data)
        })
        .await
        .ok()
        .flatten();
        if let Some((host, port)) = endpoint {
            let reachable =
                launcher_net::tcp_fallback::raknet_reachable_async(host.clone(), port).await;
            Some((host, port, reachable))
        } else {
            None
        }
    };

    let (
        identity,
        fresh_pack_res,
        prefetched_game_leg,
        prefetched_pack_valid,
        prefetched_plan,
        prefetched_raknet,
    ) = tokio::try_join!(
        identity_fut,
        async { Ok::<_, String>(fresh_pack_fut.await) },
        async { Ok::<_, String>(game_leg_fut.await) },
        async { Ok::<_, String>(pack_valid_fut.await) },
        async { Ok::<_, String>(runtime_plan_fut.await) },
        async { Ok::<_, String>(raknet_fut.await) },
    )?;
    // A cached (or missing) version check may predate a release: launching the
    // stale pack would only die at the server gate with a manual close-the-game
    // and-update step. Re-check the published manifest here so the UI routes to
    // the update screen instead. An unreachable manifest is fail-open (offline
    // launch keeps working); a positive mismatch fails closed.
    let pack = match fresh_pack_res {
        Some(Ok(fresh)) => {
            let installed_hash = installed_pack(&game_dir_path).0;
            if let Some(stale) = stale_pack_message(&installed_hash, &fresh.meta) {
                return Err(stale);
            }
            *state.pack.write().await = Some(fresh.clone());
            Some(fresh)
        }
        Some(Err(error)) if config.active_profile.is_test() => return Err(error),
        Some(Err(error)) => {
            log::warn!("launch: pack manifest unreachable, using cached state: {error}");
            offline_pack_for_launch(cached_pack, config.active_profile)
        }
        None => cached_pack,
    };
    let prefetched = PrefetchedLaunch {
        game_leg: prefetched_game_leg,
        pack_files_valid: prefetched_pack_valid,
        runtime_plan: prefetched_plan,
        raknet_probe: prefetched_raknet,
    };
    launch_with_identity_prefetched(
        state,
        pending,
        config,
        identity,
        pack,
        launcher_version,
        window,
        running,
        prefetched,
    )
    .await
}

/// Everything after the session check, in the exact `commands.rs` order. A
/// separate fn (no behaviour change) so tests can drive the launch with a
/// fabricated identity and fixtures instead of the account network.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn launch_with_identity(
    state: &LauncherAppState,
    pending: &PendingRoom,
    config: LauncherConfig,
    identity: GameIdentity,
    pack: Option<PackState>,
    launcher_version: &str,
    window: LaunchWindow,
    running: GameSession,
) -> Result<(), String> {
    launch_with_identity_prefetched(
        state,
        pending,
        config,
        identity,
        pack,
        launcher_version,
        window,
        running,
        PrefetchedLaunch::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn launch_with_identity_prefetched(
    state: &LauncherAppState,
    pending: &PendingRoom,
    config: LauncherConfig,
    identity: GameIdentity,
    pack: Option<PackState>,
    launcher_version: &str,
    window: LaunchWindow,
    running: GameSession,
    prefetched: PrefetchedLaunch,
) -> Result<(), String> {
    let LaunchWindow { hide, restore } = window;
    let frozen = launcher_core::dev::freeze_pack();
    let ram_mb = config.ram_mb;
    let game_dir = config.game_dir.clone();
    let game_dir_path = PathBuf::from(&game_dir);

    // When auto_update is enabled and using the bundled runtime, route a
    // missing or outdated bundled Java to Updates instead of failing with a
    // dead-end error.
    if config.auto_update && !frozen && config.java_path.trim().is_empty() {
        if let Some(java_info) = pack.as_ref().and_then(|p| p.info.java_for_this_platform()) {
            if !java_runtime_ready(&game_dir_path, &java_info.version) {
                return Err(
                    "PACK_REPAIR: Java runtime is missing or outdated. Open Updates to repair it, then launch again."
                        .to_string(),
                );
            }
        }
    }

    let java = resolved_java_path(&config);
    if java == "java" && !system_java_available() {
        return Err(
            "Java runtime is not installed. Open Updates to install it or select a Java executable in Settings."
                .to_string(),
        );
    }

    std::fs::create_dir_all(&game_dir_path).map_err(|e| e.to_string())?;
    let _tracking = launcher_net::installed_files::begin(&state.app_data_dir, &game_dir_path)?;
    // A same-size-corrupted pack must not survive a launch: refuse with a
    // stable prefix so the UI routes into the sync (which heals) instead of
    // showing a dead-end error. Skipped for frozen dev packs.
    // Overlap the Workshop Game-leg manifest fetch with the local pack check
    // when neither was already prefetched in `launch_game`.
    let verify_fut = async {
        if !frozen {
            if let Some(files_valid) = prefetched.pack_files_valid {
                let verifiable = match &pack {
                    Some(p) => installed_pack(&game_dir_path).0 == p.meta.index_hash && files_valid,
                    None => files_valid,
                };
                if !verifiable {
                    return Err(
                        "PACK_REPAIR: pack files changed or are missing. Open Updates to repair them, then launch again."
                            .to_string(),
                    );
                }
            } else {
                refuse_unverifiable_pack(&state.app_data_dir, &game_dir_path, &pack).await?;
            }
        }
        Ok::<_, String>(())
    };
    let prefetched_game_leg = prefetched.game_leg;
    let game_leg_fut = async {
        match config.active_profile {
            ClientProfile::Game | ClientProfile::TestGame | ClientProfile::TestWorkshop => {
                String::new()
            }
            ClientProfile::Workshop => {
                if pack.is_some() {
                    if let Some(leg) = prefetched_game_leg {
                        leg
                    } else {
                        game_leg_server().await
                    }
                } else {
                    state
                        .pack
                        .read()
                        .await
                        .as_ref()
                        .filter(|cached| cached.profile == ClientProfile::Game)
                        .map(|cached| cached.info.server.clone())
                        .unwrap_or_default()
                }
            }
        }
    };
    let ((), game_leg) =
        tokio::try_join!(verify_fut, async { Ok::<_, String>(game_leg_fut.await) })?;

    let (minecraft_version, loader_version_id) =
        resolve_minecraft_and_loader(pack.as_ref(), &game_dir_path);
    let game_server = launch_cross_check_server(
        config.active_profile,
        pack.as_ref().map(|pack| pack.info.server.as_str()),
        &game_leg,
    );
    let quick_play = config.target(&game_server)?;
    // Dev build: another server, or none at all so the game opens on the title screen.
    let dev_override = launcher_core::dev::server_override();
    let from_dev_override = dev_override.is_some();
    let mut quick_play = dev_override.unwrap_or(quick_play);
    // TCP fallback (proxy#74 U3): the proxy routes TCP 25565 logins to the Game.
    // A remembered RakNet failure (<24 h) skips the probe; otherwise one
    // unconnected ping runs concurrently with the runtime dependency check below
    // (or reuses the speculative probe already completed in `launch_game`).
    let mut via_tcp_fallback = false;
    let mut pending_raknet_probe: Option<(
        String,
        String,
        u16,
        launcher_net::tcp_fallback::FallbackState,
        u64,
    )> = None;
    if let Some(target) = quick_play.clone() {
        if tcp_fallback_allowed(
            config.active_profile,
            &target,
            &game_server,
            from_dev_override,
        ) {
            let known = known_route(&config, &target, &state.app_data_dir);
            if known != target {
                quick_play = Some(known);
                via_tcp_fallback = true;
            } else if !config.force_tcp {
                if let Some((host, port)) = launcher_net::tcp_fallback::raknet_endpoint(&target) {
                    let fallback_state =
                        launcher_net::tcp_fallback::FallbackState::load(&state.app_data_dir);
                    let now = launcher_net::tcp_fallback::now_secs();
                    pending_raknet_probe = Some((target, host, port, fallback_state, now));
                }
            }
        }
    }

    log::info!(
        "Launching game: java={java}, ram={ram_mb}MB, dir={game_dir}, user={}",
        identity.username
    );

    let prefetched_plan = prefetched.runtime_plan.filter(|plan| {
        plan.matches(
            &game_dir_path,
            &minecraft_version,
            loader_version_id.as_deref(),
        )
    });
    let prefetched_raknet = prefetched.raknet_probe;
    let route_missing_runtime = config.auto_update && !frozen;

    let runtime_plan = {
        state.downloader.reset_cancel();
        emit_status(
            &state.events,
            "launch",
            tr!(
                "Проверка компонентов игры",
                "Перевірка компонентів гри",
                "Checking game components"
            ),
            false,
        );

        let deps_fut = async {
            let plan = if let Some(plan) = prefetched_plan {
                plan
            } else {
                // A profile truncated by a killed update must heal here, not die in
                // build_launch_args with a parse error (#68).
                if let Some((minecraft, loader)) = pack.as_ref().and_then(|pack| {
                    pack.meta
                        .loader
                        .as_deref()
                        .map(|loader| (pack.meta.minecraft.as_str(), loader))
                }) {
                    launcher_net::minecraft::ensure_loader_profile(
                        &game_dir_path,
                        minecraft,
                        loader,
                    )
                    .await?;
                }
                launcher_net::minecraft::plan_launch_dependencies(
                    &game_dir_path,
                    &minecraft_version,
                    loader_version_id.as_deref(),
                )
                .await?
            };
            if route_missing_runtime && plan.needs_downloads() {
                return Err(
                    "PACK_REPAIR: game runtime files are missing. Open Updates to repair them, then launch again."
                        .to_string(),
                );
            }
            state.downloader.add_grand_total(plan.total_bytes());
            if plan.needs_work() {
                let launch_status = minecraft_status_sink(&state.events);
                launcher_net::minecraft::execute_download_plan(
                    &state.downloader,
                    &launch_status,
                    &plan,
                )
                .await?;
            }
            Ok::<_, String>(plan)
        };

        let raknet_fut = async {
            if let Some((target, host, port, fallback_state, now)) = pending_raknet_probe {
                let reachable = match &prefetched_raknet {
                    Some((ph, pp, ok)) if ph == &host && *pp == port => *ok,
                    _ => {
                        launcher_net::tcp_fallback::raknet_reachable_async(host.clone(), port).await
                    }
                };
                Some((target, host, port, fallback_state, now, reachable))
            } else {
                None
            }
        };

        let (plan, raknet_res) =
            tokio::try_join!(deps_fut, async { Ok::<_, String>(raknet_fut.await) })?;
        if let Some((target, host, port, mut fallback_state, now, reachable)) = raknet_res {
            if !reachable {
                log::warn!("RakNet path to {host}:{port} unreachable, using TCP fallback");
                fallback_state.record(&host, now);
                if let Err(error) = fallback_state.save(&state.app_data_dir, now) {
                    log::warn!("Cannot persist TCP fallback state: {error}");
                }
                quick_play = launcher_net::tcp_fallback::tcp_target_for(&target).or(quick_play);
                via_tcp_fallback = true;
            }
        }
        plan
    };

    if let Err(error) = seed_game_options(&game_dir_path) {
        log::warn!("Cannot write default game options: {error}");
    }

    emit_status(
        &state.events,
        "launch",
        tr!(
            "Подготовка запуска",
            "Підготовка запуску",
            "Preparing launch"
        ),
        false,
    );
    let args = launcher_net::minecraft::build_launch_args_from_plan(
        &runtime_plan,
        ram_mb,
        &identity,
        None,
        // Launcher crate version, passed in from the shell (core crates are 0.0.0).
        launcher_version,
    )?;

    if !config.pre_launch_command.trim().is_empty() {
        emit_status(
            &state.events,
            "launch",
            tr!(
                "Выполнение команды перед запуском",
                "Виконання команди перед запуском",
                "Running pre-launch command"
            ),
            false,
        );
        let hook_config = config.clone();
        let hook_java = java.clone();
        let result = tokio::task::spawn_blocking(move || {
            launcher_net::launch_hooks::run_hook(
                &hook_config.pre_launch_command,
                &hook_config,
                &hook_java,
                None,
            )
        })
        .await
        .map_err(|e| format!("Pre-launch task failed: {e}"))
        .and_then(|result| result);
        // A user hook (e.g. display switching) must not block the game itself.
        if let Err(error) = result {
            log::warn!("Pre-launch command failed: {error}");
            emit_status(
                &state.events,
                "hook-error",
                tr!(
                    format!("Команда перед запуском: {error}"),
                    format!("Команда перед запуском: {error}"),
                    format!("Pre-launch command: {error}")
                ),
                false,
            );
        }
    }
    emit_status(
        &state.events,
        "launch",
        if via_tcp_fallback {
            tr!(
                "Запуск игры: вход по TCP",
                "Запуск гри: вхід через TCP",
                "Starting the game: TCP login"
            )
        } else {
            tr!("Запуск игры", "Запуск гри", "Starting the game")
        },
        false,
    );
    let pending_room = crate::rooms::pending_room(pending)
        .filter(|_| config.active_profile == ClientProfile::Game);
    let bridge_dir = config.bridge_dir(&state.app_data_dir);
    std::fs::create_dir_all(&bridge_dir).map_err(|e| e.to_string())?;
    if let Some(id) = pending_room.as_ref() {
        crate::rooms::write_request(state, id)?;
    } else {
        let _ = std::fs::remove_file(bridge_dir.join("room-request.json"));
    }
    let _ = std::fs::remove_file(bridge_dir.join("game-presence.json"));
    let spec = game_spec(
        &java,
        args,
        pack.as_ref(),
        &bridge_dir,
        quick_play.as_deref(),
        &game_dir_path,
    );
    let mut child = match state.game.play_standby(&spec) {
        Some(child) => child,
        None => {
            let output = game_log(&game_dir_path)?;
            let mut command = spec.command();
            if let Some(server) = quick_play.as_deref() {
                command.args(["--quickPlayMultiplayer", server]);
            }
            command
                .stdin(std::process::Stdio::null())
                .stdout(output.try_clone().map_err(|e| e.to_string())?)
                .stderr(output)
                .spawn()
                .map_err(|e| format!("Failed to spawn game process: {e}"))?
        }
    };
    running.started();
    {
        let mut value = pending.0.lock().unwrap();
        if *value == pending_room {
            *value = None;
        }
    }
    if config.hide_while_playing {
        hide();
    }
    log::info!("Game process spawned (pid {})", child.id());
    emit_status(
        &state.events,
        "launch",
        tr!("Игра запущена", "Гру запущено", "Game is running"),
        false,
    );
    let events = state.events.clone();
    std::thread::spawn(move || {
        let _running = running;
        let exit = child.wait();
        _running.finishing();
        restore();
        match exit {
            Ok(exit) => {
                let result = launcher_net::launch_hooks::run_hook(
                    &config.post_exit_command,
                    &config,
                    &java,
                    exit.code(),
                );
                let message = match result {
                    Ok(()) => format!("Game exited ({exit})"),
                    Err(error) => {
                        emit_status(
                            &events,
                            "hook-error",
                            tr!(
                                format!("Команда после выхода: {error}"),
                                format!("Команда після виходу: {error}"),
                                format!("Post-exit command: {error}")
                            ),
                            false,
                        );
                        format!("Post-exit command failed: {error}")
                    }
                };
                emit_status(&events, "exited", message, false);
            }
            Err(error) => emit_status(
                &events,
                "exited",
                format!("Failed to wait for game: {error}"),
                false,
            ),
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_state;
    use super::*;
    use crate::{EventSink, LauncherEvent};
    use std::sync::{Arc, Mutex as StdMutex};

    /// The single-installation tracking guard is process-wide: tests driving
    /// launch_with_identity serialize on it so parallel runs cannot fail with
    /// "Another installation is being tracked". Poison-tolerant: a failing
    /// test must not fail the rest at lock time (CI 43072204998: one assert
    /// poisoned the guard and the next test died with PoisonError).
    static TRACKING_GUARD: StdMutex<()> = StdMutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TRACKING_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Process env is process-wide too: restore on drop (including panic
    /// unwind) so a failing test cannot leak a version into the survivors.
    struct EnvVar(&'static str);

    impl EnvVar {
        fn set(key: &'static str, value: &str) -> Self {
            std::env::set_var(key, value);
            EnvVar(key)
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }

    fn pack_for(profile: ClientProfile) -> PackState {
        PackState {
            profile,
            info: launcher_net::pack::LauncherInfo {
                pack: String::new(),
                server: String::new(),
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
            meta: PackMeta {
                version: "1.0".into(),
                index_hash: "hash".into(),
                minecraft: "1.21.1".into(),
                loader: None,
            },
        }
    }

    /// A game folder with nothing to download: a version without libraries or assets and one
    /// tracked mod with a correct hash.
    fn write_offline_game(game_dir: &Path) {
        let version_json = serde_json::json!({
            "mainClass": "net.minecraft.client.main.Main",
            "assetIndex": {"id": "test-index", "url": "https://example.com/index.json"},
            "assets": "test-index",
            "downloads": {"client": {"url": "https://example.com/client.jar", "size": 3}},
            "libraries": [],
            "arguments": {"game": ["--username", "${auth_player_name}"]},
        });
        let version_dir = game_dir.join("versions").join("9.9.9-test");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("9.9.9-test.json"),
            serde_json::to_string(&version_json).unwrap(),
        )
        .unwrap();
        std::fs::write(version_dir.join("9.9.9-test.jar"), b"mc!").unwrap();
        let index_dir = game_dir.join("assets").join("indexes");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(index_dir.join("test-index.json"), r#"{"objects": {}}"#).unwrap();

        // The launch-time repair gate needs a verifiable pack: one tracked
        // mod with a correct hash (same shape as install.rs's pack_phase test).
        let mod_jar = game_dir.join("mods").join("order-mod.jar");
        std::fs::create_dir_all(mod_jar.parent().unwrap()).unwrap();
        std::fs::write(&mod_jar, b"order-bytes").unwrap();
        std::fs::write(
            game_dir.join("packwiz.json"),
            serde_json::to_string(&serde_json::json!({ "cachedFiles": {
                "order-mod": {
                    "cachedLocation": "mods/order-mod.jar",
                    "hash": {
                        "type": "sha256",
                        "value": launcher_net::download::Downloader::sha256_file(&mod_jar)
                            .unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn play_uses_the_game_loaded_ahead_instead_of_starting_another() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = serial();
        let _minecraft_version = EnvVar::set("BLOCKFIELD_MINECRAFT_VERSION", "9.9.9-test");
        let root = std::env::temp_dir().join(format!("bf-start-ahead-{}", std::process::id()));
        let game_dir = root.join("game");
        write_offline_game(&game_dir);
        let starts = root.join("starts.log");
        let java = root.join("fake-java.sh");
        std::fs::write(
            &java,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"-version\" ]; then echo 'openjdk version \"21.0.5\"' >&2; exit 0; fi\n\
                 echo \"start $BLOCKFIELD_STANDBY\" >> '{0}'\n\
                 read order && echo \"order $order\" >> '{0}'\n",
                starts.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = LauncherConfig {
            game_dir: game_dir.to_string_lossy().to_string(),
            java_path: java.to_string_lossy().to_string(),
            ..LauncherConfig::default()
        }
        .validated_active()
        .unwrap();
        let state = test_state(root.join("app-data"), config.clone());
        let identity = GameIdentity {
            username: "AheadTest".to_string(),
            uuid: "00000000-0000-0000-0000-000000000000".to_string(),
            access_token: "test-token".to_string(),
        };
        let args = launcher_net::minecraft::build_launch_args(
            &game_dir,
            config.ram_mb,
            "9.9.9-test",
            None,
            &identity,
            None,
            "9.9.9-test-launcher",
        )
        .unwrap();
        let spec = game_spec(
            &resolved_java_path(&config),
            args,
            None,
            &config.bridge_dir(&state.app_data_dir),
            config.target("").unwrap().as_deref(),
            &game_dir,
        );
        let game = StandbyGame::spawn(spec, game_log(&game_dir).unwrap()).unwrap();
        state.game.keep_standby(game);

        let exited = Arc::new(StdMutex::new(false));
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(launch_with_identity(
                &state,
                &PendingRoom::default(),
                config,
                identity,
                None,
                "9.9.9-test-launcher",
                LaunchWindow {
                    hide: Box::new(|| {}),
                    restore: Box::new({
                        let exited = exited.clone();
                        move || *exited.lock().unwrap() = true
                    }),
                },
                state.game.begin().unwrap(),
            ))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !*exited.lock().unwrap() {
            assert!(std::time::Instant::now() < deadline, "the game never ended");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&starts).unwrap(),
            "start 1\norder play\n"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_game_loads_ahead_only_with_memory_to_spare() {
        assert!(standby_fits(4_096, Some(6_144)));
        assert!(!standby_fits(4_096, Some(6_143)));
        assert!(!standby_fits(4_096, None));
    }

    #[test]
    fn offline_launch_drops_a_cached_pack_of_the_other_profile() {
        assert!(
            offline_pack_for_launch(Some(pack_for(ClientProfile::Game)), ClientProfile::Game)
                .is_some()
        );
        assert!(offline_pack_for_launch(
            Some(pack_for(ClientProfile::Workshop)),
            ClientProfile::Workshop
        )
        .is_some());
        // Switched profile after the check + lost manifest: the Game pack's
        // index hash must not verify the Workshop dir (PACK_REPAIR). Uncached.
        assert!(offline_pack_for_launch(
            Some(pack_for(ClientProfile::Game)),
            ClientProfile::Workshop
        )
        .is_none());
        assert!(offline_pack_for_launch(
            Some(pack_for(ClientProfile::Workshop)),
            ClientProfile::Game
        )
        .is_none());
        assert!(offline_pack_for_launch(None, ClientProfile::Game).is_none());
    }

    #[test]
    fn online_workshop_launch_checks_the_game_leg_not_the_packs_own_server() {
        // #57 / #159 fail-before: launch_game fed the ACTIVE pack's server into
        // target(), and the Workshop pack manifest carries its own server on
        // the Workshop host by design, so every online Workshop launch
        // errored with «Мастерской нужен отдельный адрес…».
        let workshop_pack_server = "raknet;workshop.blockfield.pro:25567";
        let game_leg_server = "raknet;play.blockfield.pro:25566";
        let config = LauncherConfig {
            active_profile: ClientProfile::Workshop,
            workshop_server: workshop_pack_server.into(),
            ..LauncherConfig::default()
        };
        assert_eq!(
            config.target(workshop_pack_server).unwrap_err(),
            "Мастерской нужен отдельный адрес: смена порта игрового адреса не меняет профиль."
        );
        let cross_check = launch_cross_check_server(
            ClientProfile::Workshop,
            Some(workshop_pack_server),
            game_leg_server,
        );
        assert_eq!(cross_check, game_leg_server);
        let target = config.target(&cross_check).unwrap();
        assert_eq!(target.as_deref(), Some(workshop_pack_server));
        assert!(config
            .target("raknet;workshop.blockfield.pro:25566")
            .is_err());
        assert_eq!(
            launch_cross_check_server(
                ClientProfile::TestWorkshop,
                Some(workshop_pack_server),
                game_leg_server
            ),
            workshop_pack_server
        );
        assert_eq!(
            launch_cross_check_server(ClientProfile::Game, Some(game_leg_server), ""),
            game_leg_server
        );
    }

    #[test]
    fn tcp_fallback_never_applies_to_workshop_or_dev_override() {
        let game_server = "raknet;play.example:25566";
        let target = "raknet;play.example:25566";
        assert!(tcp_fallback_allowed(
            ClientProfile::Game,
            target,
            game_server,
            false
        ));
        assert!(!tcp_fallback_allowed(
            ClientProfile::Workshop,
            target,
            game_server,
            false
        ));
        assert!(!tcp_fallback_allowed(
            ClientProfile::Game,
            "raknet;custom.example:25566",
            game_server,
            false
        ));
        assert!(!tcp_fallback_allowed(
            ClientProfile::Game,
            target,
            game_server,
            true
        ));
    }

    #[test]
    fn force_tcp_skips_speculative_raknet_probe() {
        let dir =
            std::env::temp_dir().join(format!("blockfield-force-tcp-probe-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let artifact = || launcher_net::pack::Artifact {
            url: "https://example.invalid/tool.jar".into(),
            sha256: "0".repeat(64),
            source: None,
        };
        let pack = PackState {
            profile: ClientProfile::Game,
            info: launcher_net::pack::LauncherInfo {
                pack: "https://example.invalid/pack.toml".into(),
                server: "raknet;play.example:25566".into(),
                skins: None,
                installer: artifact(),
                bootstrap: artifact(),
                java: Default::default(),
                pack_mirrors: Vec::new(),
            },
            meta: launcher_net::pack::PackMeta {
                version: "1.0.0".into(),
                index_hash: "0".repeat(64),
                minecraft: "1.21.1".into(),
                loader: Some("0.16.14".into()),
            },
        };
        let mut cfg = LauncherConfig::default();
        assert_eq!(
            speculative_raknet_endpoint(&cfg, Some(&pack), &dir),
            Some(("play.example".into(), 25566))
        );
        cfg.force_tcp = true;
        assert_eq!(speculative_raknet_endpoint(&cfg, Some(&pack), &dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Offline Workshop launch after a profile switch: the manifest is
    /// unreachable and the only cached pack was checked for Game, so the
    /// launch drops it (pack=None). The Workshop target must still resolve
    /// locally with no network request: the cached Game launcher info
    /// supplies the Game host for validation, and the game spawns with
    /// BLOCKFIELD_SERVER set to the configured Workshop address.
    #[test]
    fn offline_workshop_launch_uses_cached_game_server_without_network() {
        if cfg!(windows) {
            eprintln!("skipped: the fake java is a unix shell script");
            return;
        }
        let _tracking_guard = serial();
        let unique = format!(
            "blockfield-workshop-offline-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let app_data = root.join("app-data");
        let game_dir = root.join("game");
        let workshop_dir = root.join("workshop-game");
        std::fs::create_dir_all(&workshop_dir).unwrap();
        std::fs::create_dir_all(&game_dir).unwrap();
        let server_file = root.join("blockfield-server.txt");
        let release = root.join("release");
        let order_log = root.join("order.log");

        // Same offline fixtures as the launch-order test, in the Workshop dir:
        // every runtime file resolve hits local disk, so the dependency pass
        // runs with no network.
        let _minecraft_version = EnvVar::set("BLOCKFIELD_MINECRAFT_VERSION", "9.9.9-test");
        let version_json = serde_json::json!({
            "mainClass": "net.minecraft.client.main.Main",
            "assetIndex": {"id": "test-index", "url": "https://example.com/index.json"},
            "assets": "test-index",
            "downloads": {"client": {"url": "https://example.com/client.jar", "size": 3}},
            "libraries": [],
            "arguments": {"game": ["--username", "${auth_player_name}"]},
        });
        let version_dir = workshop_dir.join("versions").join("9.9.9-test");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("9.9.9-test.json"),
            serde_json::to_string(&version_json).unwrap(),
        )
        .unwrap();
        std::fs::write(version_dir.join("9.9.9-test.jar"), b"mc!").unwrap();
        let index_dir = workshop_dir.join("assets").join("indexes");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(index_dir.join("test-index.json"), r#"{"objects": {}}"#).unwrap();

        // Uncached repair gate needs a verifiable install: one tracked mod
        // with a correct hash.
        let mod_jar = workshop_dir.join("mods").join("offline-mod.jar");
        std::fs::create_dir_all(mod_jar.parent().unwrap()).unwrap();
        std::fs::write(&mod_jar, b"offline-bytes").unwrap();
        std::fs::write(
            workshop_dir.join("packwiz.json"),
            serde_json::to_string(&serde_json::json!({ "cachedFiles": {
                "offline-mod": {
                    "cachedLocation": "mods/offline-mod.jar",
                    "hash": {
                        "type": "sha256",
                        "value": launcher_net::download::Downloader::sha256_file(&mod_jar)
                            .unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();

        // Fake java: answers -version (validated_active runs it), otherwise
        // records the Workshop target it was given, then blocks until the
        // test releases it so exit/restore ordering stays deterministic.
        let java = root.join("fake-java.sh");
        std::fs::write(
            &java,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"-version\" ]; then\n\
                   echo 'openjdk version \"21.0.5\"' >&2\n\
                   exit 0\n\
                 fi\n\
                 echo \"$BLOCKFIELD_SERVER\" > '{}'\n\
                 echo spawn >> '{}'\n\
                 i=0\n\
                 while [ ! -f '{}' ] && [ $i -lt 600 ]; do\n\
                   sleep 0.05\n\
                   i=$((i+1))\n\
                 done\n\
                 exit 0\n",
                server_file.display(),
                order_log.display(),
                release.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&java).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&java, perms).unwrap();
        }

        let received = Arc::new(StdMutex::new(Vec::new()));
        let sink: EventSink = Arc::new({
            let received = received.clone();
            move |event| received.lock().unwrap().push(event)
        });
        // The built-in Workshop host: the only address trusted without a
        // known Game host (target() refuses a custom address offline).
        let workshop_server = "raknet;workshop.blockfield.pro:25567";
        let config = LauncherConfig {
            game_dir: game_dir.to_string_lossy().to_string(),
            workshop_game_dir: workshop_dir.to_string_lossy().to_string(),
            workshop_java_path: java.to_string_lossy().to_string(),
            workshop_server: workshop_server.to_string(),
            active_profile: ClientProfile::Workshop,
            ..LauncherConfig::default()
        };
        let config = config.validated_active().unwrap();
        let mut state = test_state(app_data.clone(), config.clone());
        state.events = sink;
        // The pre-switch check cached the Game pack; launch_game drops it for
        // verification (pack=None) but state still holds its launcher info.
        *state.pack.blocking_write() = Some(PackState {
            profile: ClientProfile::Game,
            info: launcher_net::pack::LauncherInfo {
                pack: "https://example.com/pack.toml".to_string(),
                server: "raknet;game.example:25566".to_string(),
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
            meta: PackMeta {
                version: "1.0".into(),
                index_hash: "hash".into(),
                minecraft: "1.21.1".into(),
                loader: None,
            },
        });
        let pending = PendingRoom::default();
        let identity = GameIdentity {
            username: "WorkshopOfflineTest".to_string(),
            uuid: "00000000-0000-0000-0000-000000000000".to_string(),
            access_token: "test-token".to_string(),
        };
        let window = LaunchWindow {
            hide: Box::new(|| {}),
            restore: Box::new({
                let order_log = order_log.clone();
                move || {
                    use std::io::Write;
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&order_log)
                        .unwrap()
                        .write_all(b"restore\n")
                        .unwrap();
                }
            }),
        };

        // pack=None is what launch_game passes after offline_pack_for_launch
        // drops the other profile's cached pack. Before the fix this fetches
        // the Workshop launcher.json over the network and fails offline;
        // after it the cached Game host validates the Workshop target locally.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _operation = state.begin_operation().unwrap();
                let running = state.game.begin().unwrap();
                launch_with_identity(
                    &state,
                    &pending,
                    config,
                    identity,
                    None,
                    "9.9.9-test-launcher",
                    window,
                    running,
                )
                .await
                .unwrap();
            });

        // The child saw the configured Workshop address, with no fetch: the
        // pack URL is unset here, so any launcher.json request would have
        // failed before spawning.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            // `>` creates the file before the child writes a byte: a 0-byte
            // read is the shell's creat/write window, not the value (a real
            // empty BLOCKFIELD_SERVER still writes "\n", so this retries only
            // the transient window and still fails fast on a genuine mismatch).
            if let Ok(target) = std::fs::read_to_string(&server_file) {
                if !target.is_empty() {
                    assert_eq!(target.trim(), workshop_server);
                    break;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fake java never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        std::fs::write(&release, b"go").unwrap();
        loop {
            let log = std::fs::read_to_string(&order_log).unwrap_or_default();
            let exited = received.lock().unwrap().iter().any(|event| {
                matches!(event, LauncherEvent::Status(payload) if payload.phase == "exited")
            });
            if log.lines().any(|line| line == "restore") && exited {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "exit thread did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    /// Offline Workshop launch with a custom address and no cached Game host
    /// (never checked online): the distinct-host check cannot run, so the
    /// launch refuses instead of risking the Game server. Only the built-in
    /// Workshop host is trusted without a known Game host.
    #[test]
    fn offline_workshop_launch_with_custom_address_and_no_cached_host_refuses() {
        if cfg!(windows) {
            eprintln!("skipped: the fake java is a unix shell script");
            return;
        }
        let _tracking_guard = serial();
        let unique = format!(
            "blockfield-workshop-refuse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let app_data = root.join("app-data");
        let workshop_dir = root.join("workshop-game");
        std::fs::create_dir_all(&workshop_dir).unwrap();

        // Verifiable install so the repair gate (which runs before target
        // resolution) lets the launch reach the server-target check.
        let mod_jar = workshop_dir.join("mods").join("offline-mod.jar");
        std::fs::create_dir_all(mod_jar.parent().unwrap()).unwrap();
        std::fs::write(&mod_jar, b"offline-bytes").unwrap();
        std::fs::write(
            workshop_dir.join("packwiz.json"),
            serde_json::to_string(&serde_json::json!({ "cachedFiles": {
                "offline-mod": {
                    "cachedLocation": "mods/offline-mod.jar",
                    "hash": {
                        "type": "sha256",
                        "value": launcher_net::download::Downloader::sha256_file(&mod_jar)
                            .unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();

        // Any existing executable: resolved_java_path only checks existence
        // here (no -version probe outside validated_active), and the launch
        // must refuse before spawning it.
        let java = std::env::current_exe().unwrap();
        let config = LauncherConfig {
            game_dir: workshop_dir.to_string_lossy().to_string(),
            workshop_game_dir: workshop_dir.to_string_lossy().to_string(),
            java_path: java.to_string_lossy().to_string(),
            workshop_server: "raknet;play.example:25567".to_string(),
            active_profile: ClientProfile::Workshop,
            ..LauncherConfig::default()
        };
        let state = test_state(app_data, config.clone());
        let pending = PendingRoom::default();
        let identity = GameIdentity {
            username: "WorkshopRefuseTest".to_string(),
            uuid: "00000000-0000-0000-0000-000000000000".to_string(),
            access_token: "test-token".to_string(),
        };
        let window = LaunchWindow {
            hide: Box::new(|| {}),
            restore: Box::new(|| {}),
        };

        // pack=None and no cached pack: game_server is empty (never checked),
        // so a custom Workshop address must refuse without any network.
        let error = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _operation = state.begin_operation().unwrap();
                let running = state.game.begin().unwrap();
                launch_with_identity(
                    &state,
                    &pending,
                    config,
                    identity,
                    None,
                    "9.9.9-test-launcher",
                    window,
                    running,
                )
                .await
            });
        let error = error.unwrap_err();
        assert!(
            error.contains("Нет связи"),
            "custom offline address must refuse, got: {error}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_pack_message_fires_only_on_index_mismatch() {
        let meta = PackMeta {
            version: "2.80.0".into(),
            index_hash: "new-hash".into(),
            minecraft: "1.21.1".into(),
            loader: None,
        };
        assert!(stale_pack_message("new-hash", &meta).is_none());
        let stale = stale_pack_message("old-hash", &meta).expect("stale pack must refuse launch");
        assert!(stale.starts_with("PACK_STALE"), "{stale}");
        assert!(stale.contains("2.80.0"), "{stale}");
    }

    #[test]
    fn auto_launch_continues_only_play_triggered_syncs() {
        assert!(should_auto_launch_after_sync(
            "complete", true, false, false
        ));
        assert!(should_auto_launch_after_sync(
            "uptodate", true, false, false
        ));
        assert!(!should_auto_launch_after_sync(
            "complete", false, false, false
        ));
        for phase in ["checking", "downloading", "verifying", "launching", "error"] {
            assert!(
                !should_auto_launch_after_sync(phase, true, false, false),
                "{phase}"
            );
        }
        assert!(!should_auto_launch_after_sync(
            "complete", true, true, false
        ));
        assert!(!should_auto_launch_after_sync(
            "complete", true, false, true
        ));
    }

    #[test]
    fn game_options_are_seeded_once_and_never_overwrite_the_player() {
        let dir = std::env::temp_dir().join(format!(
            "blockfield-options-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let options = dir.join("options.txt");

        seed_game_options(&dir).unwrap();
        let seeded = std::fs::read_to_string(&options).unwrap();
        assert!(seeded.contains("fullscreen:true"));
        assert!(seeded.contains("renderDistance:20"));
        assert!(seeded.contains("simulationDistance:20"));

        std::fs::write(&options, "renderDistance:8\n").unwrap();
        seed_game_options(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(&options).unwrap(),
            "renderDistance:8\n"
        );

        std::fs::write(&options, "renderDistance:8\nlang:ru_ru\n").unwrap();
        set_game_language(&dir, "uk_ua").unwrap();
        assert_eq!(
            std::fs::read_to_string(&options).unwrap(),
            "renderDistance:8\nlang:uk_ua\n"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The repair gate fires before any spawn: an empty game dir (nothing
    /// verifiable) refuses with PACK_REPAIR so the UI routes into the sync.
    /// Drives the gate helper directly: no operation lock, no tracking, so it
    /// cannot race the other launch tests on the single-installation guard.
    #[test]
    fn launch_refuses_unverifiable_pack_with_repair_routing() {
        let root = std::env::temp_dir().join(format!(
            "blockfield-launch-repair-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let app_data = root.join("app-data");
        let game_dir = root.join("game");
        std::fs::create_dir_all(&game_dir).unwrap();

        let error = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(refuse_unverifiable_pack(&app_data, &game_dir, &None));
        assert_eq!(
            error.unwrap_err(),
            "PACK_REPAIR: pack files changed or are missing. Open Updates to repair them, then launch again."
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Order proof with a fake java (a shell script that exits 0): the
    /// room-request bridge file is written before spawn, pending is cleared
    /// after spawn, hide runs once, restore runs after exit, statuses arrive
    /// in launch order. Unix only: the fake java is a shell script.
    #[test]
    fn launch_order_bridge_then_spawn_then_clear_hide_restore() {
        if cfg!(windows) {
            eprintln!("skipped: the fake java is a unix shell script");
            return;
        }
        let _tracking_guard = serial();
        let unique = format!(
            "blockfield-launch-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let app_data = root.join("app-data");
        let game_dir = root.join("game");
        std::fs::create_dir_all(&game_dir).unwrap();
        let order_log = root.join("order.log");

        // A version fixture with no libraries/assets to fetch: every runtime
        // file resolve hits local disk, so ensure_launch_dependencies and
        // build_launch_args run with no network.
        let _minecraft_version = EnvVar::set("BLOCKFIELD_MINECRAFT_VERSION", "9.9.9-test");
        write_offline_game(&game_dir);

        // Fake java: answers -version like a real runtime (validated_active
        // runs it), otherwise records the spawn and what it could see, then
        // blocks until the test releases it so exit/restore ordering is
        // deterministic instead of a scheduling race.
        let release = root.join("release");
        let java = root.join("fake-java.sh");
        std::fs::write(
            &java,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"-version\" ]; then\n\
                   echo 'openjdk version \"21.0.5\"' >&2\n\
                   exit 0\n\
                 fi\n\
                 echo spawn >> '{}'\n\
                 if [ -f \"$BLOCKFIELD_BRIDGE_DIR/room-request.json\" ]; then\n\
                   echo spawn-room-request-present >> '{}'\n\
                 else\n\
                   echo spawn-room-request-missing >> '{}'\n\
                 fi\n\
                 i=0\n\
                 while [ ! -f '{}' ] && [ $i -lt 600 ]; do\n\
                   sleep 0.05\n\
                   i=$((i+1))\n\
                 done\n\
                 exit 0\n",
                order_log.display(),
                order_log.display(),
                order_log.display(),
                release.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&java).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&java, perms).unwrap();
        }

        let received = Arc::new(StdMutex::new(Vec::new()));
        let sink: EventSink = Arc::new({
            let received = received.clone();
            move |event| received.lock().unwrap().push(event)
        });
        let config = LauncherConfig {
            game_dir: game_dir.to_string_lossy().to_string(),
            java_path: java.to_string_lossy().to_string(),
            hide_while_playing: true,
            ..LauncherConfig::default()
        };
        let config = config.validated_active().unwrap();
        let mut state = test_state(app_data.clone(), config.clone());
        state.events = sink;
        let pending = PendingRoom::default();
        *pending.0.lock().unwrap() = Some("lobby".to_string());
        let identity = GameIdentity {
            username: "OrderTest".to_string(),
            uuid: "00000000-0000-0000-0000-000000000000".to_string(),
            access_token: "test-token".to_string(),
        };

        let append_line = {
            let order_log = order_log.clone();
            move |line: &str| {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&order_log)
                    .unwrap()
                    .write_all(format!("{line}\n").as_bytes())
                    .unwrap();
            }
        };
        let window = LaunchWindow {
            hide: Box::new({
                let append_line = append_line.clone();
                move || append_line("hide")
            }),
            restore: Box::new({
                let append_line = append_line.clone();
                move || append_line("restore")
            }),
        };

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _operation = state.begin_operation().unwrap();
                let running = state.game.begin().unwrap();
                launch_with_identity(
                    &state,
                    &pending,
                    config,
                    identity,
                    None,
                    "9.9.9-test-launcher",
                    window,
                    running,
                )
                .await
                .unwrap();
            });

        // The child blocks on the release file, so after launch returns the
        // post-spawn steps (clear, hide, status) have all run synchronously.
        assert_eq!(
            std::fs::read_to_string(&order_log)
                .unwrap()
                .lines()
                .filter(|line| *line == "hide")
                .count(),
            1,
            "hide runs exactly once, synchronously after spawn"
        );

        // The child has started: spawn fully happened. Wait for the child's
        // own verdict line (present/missing), not just `spawn`: appends are
        // prefix-ordered, so seeing the verdict guarantees `spawn` is there
        // too, with no second-read window between the two lines.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let log = std::fs::read_to_string(&order_log).unwrap_or_default();
            if log.lines().any(|line| {
                line == "spawn-room-request-present" || line == "spawn-room-request-missing"
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fake java never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let lines: Vec<String> = std::fs::read_to_string(&order_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(lines.contains(&"spawn-room-request-present".to_string()));
        assert!(!lines.contains(&"spawn-room-request-missing".to_string()));

        // Pending cleared after spawn: the launch cleared exactly our value.
        assert_eq!(pending.0.lock().unwrap().as_deref(), None);
        let request = std::fs::read_to_string(app_data.join("room-request.json")).unwrap();
        assert!(request.contains("\"room\":\"lobby\""), "{request}");
        assert!(!app_data.join("game-presence.json").exists());

        // Release the child; the exit thread then runs restore + hook +
        // exited status. The release is created after hide, and restore runs
        // after the child's exit, so hide < restore holds by construction.
        std::fs::write(&release, b"go").unwrap();
        loop {
            let log = std::fs::read_to_string(&order_log).unwrap_or_default();
            let exited = received.lock().unwrap().iter().any(|event| {
                matches!(event, LauncherEvent::Status(payload) if payload.phase == "exited")
            });
            if log.lines().any(|line| line == "restore") && exited {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "exit thread did not finish: order log {log:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let lines: Vec<String> = std::fs::read_to_string(&order_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let position = |line: &str| lines.iter().position(|l| l == line).unwrap();
        assert!(position("spawn") < position("restore"), "{lines:?}");
        assert!(position("hide") < position("restore"), "{lines:?}");
        assert_eq!(lines.last().map(String::as_str), Some("restore"));

        // Statuses in launch order, exited last.
        let messages: Vec<(String, String)> = received
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                LauncherEvent::Status(payload) => {
                    Some((payload.phase.to_string(), payload.message.clone()))
                }
                _ => None,
            })
            .collect();
        let phase_position = |phase: &str, message: &str| {
            messages
                .iter()
                .position(|(p, m)| p == phase && m == message)
                .unwrap()
        };
        assert!(
            phase_position("launch", "Проверка компонентов игры")
                < phase_position("launch", "Подготовка запуска")
        );
        assert!(
            phase_position("launch", "Подготовка запуска")
                < phase_position("launch", "Запуск игры")
        );
        assert!(
            phase_position("launch", "Запуск игры") < phase_position("launch", "Игра запущена")
        );
        let exited = messages
            .iter()
            .find(|(phase, _)| phase.as_str() == "exited")
            .unwrap();
        assert!(exited.1.starts_with("Game exited ("), "{exited:?}");
        assert!(game_dir.join("logs").join("launcher-game.log").exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_update_routes_missing_java_and_runtime_to_pack_repair() {
        let _tracking_guard = serial();
        let unique = format!(
            "blockfield-auto-update-repair-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let app_data = root.join("app-data");
        let game_dir = root.join("game");
        std::fs::create_dir_all(&game_dir).unwrap();

        let mod_jar = game_dir.join("mods").join("ok.jar");
        std::fs::create_dir_all(mod_jar.parent().unwrap()).unwrap();
        std::fs::write(&mod_jar, b"ok").unwrap();
        std::fs::write(
            game_dir.join("packwiz.json"),
            serde_json::to_string(&serde_json::json!({ "cachedFiles": {
                "ok": {
                    "cachedLocation": "mods/ok.jar",
                    "hash": {
                        "type": "sha256",
                        "value": launcher_net::download::Downloader::sha256_file(&mod_jar)
                            .unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(game_dir.join(".blockfield-pack-version"), "hash\n1.0\n").unwrap();

        let _minecraft_version = EnvVar::set("BLOCKFIELD_MINECRAFT_VERSION", "9.9.9-test");
        let version_json = serde_json::json!({
            "mainClass": "net.minecraft.client.main.Main",
            "assetIndex": {"id": "test-index", "url": "https://example.invalid/index.json"},
            "assets": "test-index",
            "downloads": {"client": {"url": "https://example.invalid/client.jar", "size": 3}},
            "libraries": [],
            "arguments": {"game": ["--username", "${auth_player_name}"]},
        });
        let version_dir = game_dir.join("versions").join("9.9.9-test");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("9.9.9-test.json"),
            serde_json::to_string(&version_json).unwrap(),
        )
        .unwrap();
        let index_dir = game_dir.join("assets").join("indexes");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(index_dir.join("test-index.json"), r#"{"objects": {}}"#).unwrap();

        let identity = GameIdentity {
            username: "RepairTest".to_string(),
            uuid: "00000000-0000-0000-0000-000000000000".to_string(),
            access_token: "test-token".to_string(),
        };

        // 1. Missing bundled Java routes to PACK_REPAIR when auto_update is true.
        let mut pack = pack_for(ClientProfile::Game);
        pack.meta.minecraft = "9.9.9-test".into();
        pack.info.java.insert(
            launcher_net::pack::platform_key(),
            launcher_net::pack::JavaInfo {
                version: "21.0.12".into(),
                url: "https://example.invalid/jre.tar.gz".into(),
                sha256: "a".repeat(64),
                size: 10,
                platform: String::new(),
            },
        );
        let config_bundled = LauncherConfig {
            game_dir: game_dir.to_string_lossy().to_string(),
            java_path: String::new(),
            auto_update: true,
            ..LauncherConfig::default()
        };
        let state = test_state(app_data.clone(), config_bundled.clone());
        let pending = PendingRoom::default();
        let err = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _op = state.begin_operation().unwrap();
                let running = state.game.begin().unwrap();
                launch_with_identity(
                    &state,
                    &pending,
                    config_bundled,
                    identity.clone(),
                    Some(pack.clone()),
                    "9.9.9",
                    LaunchWindow {
                        hide: Box::new(|| {}),
                        restore: Box::new(|| {}),
                    },
                    running,
                )
                .await
            })
            .unwrap_err();
        assert!(
            err.starts_with("PACK_REPAIR:"),
            "expected PACK_REPAIR for missing Java, got: {err}"
        );

        // 2. With a valid custom java path, missing client.jar still routes
        // to PACK_REPAIR.
        let java = std::env::current_exe().unwrap();
        let config_custom_java = LauncherConfig {
            game_dir: game_dir.to_string_lossy().to_string(),
            java_path: java.to_string_lossy().to_string(),
            auto_update: true,
            ..LauncherConfig::default()
        };
        let state2 = test_state(app_data, config_custom_java.clone());
        let err2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _op = state2.begin_operation().unwrap();
                let running = state2.game.begin().unwrap();
                launch_with_identity(
                    &state2,
                    &pending,
                    config_custom_java,
                    identity,
                    Some(pack),
                    "9.9.9",
                    LaunchWindow {
                        hide: Box::new(|| {}),
                        restore: Box::new(|| {}),
                    },
                    running,
                )
                .await
            })
            .unwrap_err();
        assert!(
            err2.starts_with("PACK_REPAIR:"),
            "expected PACK_REPAIR for missing client jar, got: {err2}"
        );

        std::fs::remove_dir_all(root).unwrap();
    }
}
