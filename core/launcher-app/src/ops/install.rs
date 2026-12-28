//! Modpack install/verify/cancel orchestration.
//!
//! Runs Java installation, native Rust modpack synchronization (replacing external
//! `packwiz-installer.jar`), and Minecraft runtime downloads concurrently from `t=0`,
//! feeding one unified byte-level progress stream into the UI.

use super::java::{
    adopt_bundled_java, java_missing, java_runtime_ready, resolved_java_path, system_java_available,
};
use super::pack_check::{
    installed_pack, recent_resolved_pack_url, require_pack_profile, INSTALLED_VERSION_FILE,
};
use crate::{
    DownloadMirrorPayload, EventSink, LauncherAppState, LauncherEvent, PackState,
    SyncProgressPayload,
};
use launcher_core::config::ClientProfile;
use launcher_core::tr;
use launcher_net::download::Downloader;
use launcher_net::pack::{JavaInfo, PackMeta};
use launcher_net::pack_sync::{
    MirrorSink, PackStatusSink, PackSyncOptions, SyncProgressSink, SyncStage,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Pack phase statuses the native update screen also matches to finish the download step.
pub fn pack_ready_status() -> &'static str {
    tr!(
        "Файлы пака готовы",
        "Файли пака готові",
        "Pack files are ready"
    )
}
pub fn pack_installed_status() -> &'static str {
    tr!(
        "Файлы пака уже установлены",
        "Файли пака вже встановлено",
        "Pack files are already installed"
    )
}

const BRANCH_JAVA: u8 = 1 << 0;
const BRANCH_MODPACK: u8 = 1 << 1;
const BRANCH_RUNTIME: u8 = 1 << 2;

fn branch_slot(branch: u8) -> Option<usize> {
    match branch {
        BRANCH_JAVA => Some(0),
        BRANCH_MODPACK => Some(1),
        BRANCH_RUNTIME => Some(2),
        _ => None,
    }
}

#[derive(Default)]
struct CancelState {
    active_mask: u8,
    cancelable_mask: u8,
    branch_status: [Option<(&'static str, String)>; 3],
}

/// Tracks per-branch cancellability during concurrent install phases so a
/// non-cancellable notice from one branch (e.g. frozen pack or Java unpacking)
/// never clears cancellation availability while another branch is still
/// running cancellable work, and finishing the last cancellable branch
/// immediately updates UI cancelability if a non-cancellable branch remains active.
#[derive(Clone)]
struct ParallelCancelTracker {
    state: Arc<Mutex<CancelState>>,
    events: EventSink,
}

impl ParallelCancelTracker {
    fn new(events: EventSink) -> Self {
        Self {
            state: Arc::new(Mutex::new(CancelState::default())),
            events,
        }
    }

    fn emit(&self, branch: u8, phase: &'static str, message: impl Into<String>, cancelable: bool) {
        let message = message.into();
        let any_cancelable = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if cancelable {
                st.cancelable_mask |= branch;
            } else {
                st.cancelable_mask &= !branch;
            }
            if let Some(slot) = branch_slot(branch) {
                st.branch_status[slot] = Some((phase, message.clone()));
            }
            st.cancelable_mask != 0
        };
        emit_status(&self.events, phase, message, any_cancelable);
    }

    fn finish_branch(&self, branch: u8) {
        let followup = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let was_cancelable = st.cancelable_mask != 0;
            st.active_mask &= !branch;
            st.cancelable_mask &= !branch;
            if let Some(slot) = branch_slot(branch) {
                st.branch_status[slot] = None;
            }
            if was_cancelable && st.cancelable_mask == 0 && st.active_mask != 0 {
                // Re-emit an active non-cancellable branch's status with `cancelable: false`
                // so the UI disables Cancel immediately without waiting for another event.
                [BRANCH_JAVA, BRANCH_MODPACK, BRANCH_RUNTIME]
                    .into_iter()
                    .find_map(|b| {
                        (st.active_mask & b != 0)
                            .then(|| branch_slot(b).and_then(|s| st.branch_status[s].clone()))
                            .flatten()
                    })
            } else {
                None
            }
        };
        if let Some((phase, message)) = followup {
            emit_status(&self.events, phase, message, false);
        }
    }

    fn status_sink(&self, branch: u8) -> PackStatusSink {
        let tracker = self.clone();
        Arc::new(
            move |phase: &'static str, message: &str, cancelable: bool| {
                tracker.emit(branch, phase, message, cancelable);
            },
        )
    }

    fn guard(&self, branch: u8) -> BranchCancelGuard {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_mask |= branch;
        BranchCancelGuard {
            tracker: self.clone(),
            branch,
        }
    }
}

struct BranchCancelGuard {
    tracker: ParallelCancelTracker,
    branch: u8,
}

impl Drop for BranchCancelGuard {
    fn drop(&mut self) {
        self.tracker.finish_branch(self.branch);
    }
}

pub(super) fn emit_status(
    events: &EventSink,
    phase: &'static str,
    message: impl Into<String>,
    cancelable: bool,
) {
    events(LauncherAppState::status_event(phase, message, cancelable));
}

/// Status sink for the core minecraft runtime (`launcher://status` payload).
pub(super) fn minecraft_status_sink(events: &EventSink) -> launcher_net::minecraft::StatusSink {
    let events = events.clone();
    Arc::new(
        move |phase: &'static str, message: &str, cancelable: bool| {
            events(LauncherAppState::status_event(phase, message, cancelable));
        },
    )
}

fn pack_mirror_sink(events: &EventSink) -> MirrorSink {
    let events = events.clone();
    Arc::new(move |name: String, speed: Option<String>| {
        events(LauncherEvent::DownloadMirror(DownloadMirrorPayload {
            name,
            speed,
        }));
    })
}

fn pack_status_sink(events: &EventSink) -> PackStatusSink {
    let events = events.clone();
    Arc::new(
        move |phase: &'static str, message: &str, cancelable: bool| {
            events(LauncherAppState::status_event(phase, message, cancelable));
        },
    )
}

fn pack_progress_sink(events: &EventSink) -> SyncProgressSink {
    let events = events.clone();
    Arc::new(
        move |stage: SyncStage, item: &str, done: usize, total: usize, has_network_bytes: bool| {
            events(LauncherEvent::SyncProgress(SyncProgressPayload {
                stage,
                item: item.to_string(),
                done,
                total,
                has_network_bytes,
            }));
        },
    )
}

/// The pack phase already completed for this index hash AND a real hash check
/// of the installed files passes. Unchanged files are not re-hashed (mtime+size cache).
pub(crate) fn pack_phase_complete(app_data: &Path, game_dir: &Path, index_hash: &str) -> bool {
    installed_pack(game_dir).0 == index_hash
        && launcher_net::installed_files::pack_files_valid(game_dir, app_data)
}

/// Blocking pack hash check, designed for `spawn_blocking`: a corrupt pack
/// must not survive a launch, so the check runs off the async worker.
pub(crate) async fn pack_phase_done(
    app_data: PathBuf,
    game_dir: PathBuf,
    index_hash: String,
) -> bool {
    tokio::task::spawn_blocking(move || pack_phase_complete(&app_data, &game_dir, &index_hash))
        .await
        .unwrap_or(false)
}

pub(super) async fn pack_files_valid_blocking(app_data: PathBuf, game_dir: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || {
        launcher_net::installed_files::pack_files_valid(&game_dir, &app_data)
    })
    .await
    .unwrap_or(false)
}

/// Reject a resolved mirror whose Minecraft or Fabric version disagrees with
/// the cached `pack.meta` used to prepare loader and runtime files.
fn ensure_compatible_pack_meta(expected: &PackMeta, resolved: &PackMeta) -> Result<(), String> {
    if resolved.minecraft != expected.minecraft || resolved.loader != expected.loader {
        return Err(format!(
            "Pack metadata changed (expected Minecraft {}/{}, mirror served {}/{}). Check for updates and retry.",
            expected.minecraft,
            expected.loader.as_deref().unwrap_or("none"),
            resolved.minecraft,
            resolved.loader.as_deref().unwrap_or("none"),
        ));
    }
    Ok(())
}

/// Interruptible wrapper around `resolve_reachable_pack_url` so `cancel_download`
/// aborts a slow mirror probe without waiting for network timeouts.
/// Reuses a recently proven live pack source from `check_modpack_version` when available.
async fn resolve_pack_url_cancelable(
    pack: &PackState,
    cancel: &AtomicBool,
) -> Result<(String, PackMeta), String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }
    if let Some(cached) = recent_resolved_pack_url(pack) {
        return Ok(cached);
    }
    resolve_with_cancel(
        cancel,
        launcher_net::pack::resolve_reachable_pack_url(&pack.info),
    )
    .await
}

async fn resolve_with_cancel<T, F>(cancel: &AtomicBool, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    if cancel.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }
    let cancel_wait = async {
        while !cancel.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        biased;
        () = cancel_wait => Err("Download cancelled".to_string()),
        res = fut => {
            if cancel.load(Ordering::SeqCst) {
                Err("Download cancelled".to_string())
            } else {
                res
            }
        }
    }
}

pub async fn download_modpack(state: &LauncherAppState) -> Result<(), String> {
    let _operation = state.begin_operation()?;
    if state.game.is_busy() {
        return Err("Close the game before updating files".to_string());
    }
    let pack = state
        .pack
        .read()
        .await
        .clone()
        .ok_or_else(|| "No pack info cached – call check_modpack_version first".to_string())?;
    let mut config = state.config.read().await.validated_active()?;
    require_pack_profile(&pack, config.active_profile)?;
    let game_dir = PathBuf::from(&config.game_dir);
    std::fs::create_dir_all(&game_dir).map_err(|e| format!("Failed to create game dir: {e}"))?;
    let _tracking = launcher_net::installed_files::begin(&state.app_data_dir, &game_dir)?;

    state.downloader.reset_cancel();
    let cas_root = launcher_net::cas::cas_root_for(&game_dir);
    let java = pack.info.java_for_this_platform();
    let java_wire_bytes = java
        .as_ref()
        .filter(|j| {
            !java_runtime_ready(&game_dir, &j.version)
                && !launcher_net::cas::has_object(&cas_root, &j.sha256, j.size)
        })
        .map_or(0, |j| j.size);
    state.downloader.add_grand_total(java_wire_bytes);
    let pack_total = state.downloader.hold_total();
    let runtime_total = state.downloader.hold_total();
    emit_status(
        &state.events,
        "setup",
        tr!(
            "Подготовка установки",
            "Підготовка встановлення",
            "Preparing the install"
        ),
        true,
    );
    let cancel_tracker = ParallelCancelTracker::new(state.events.clone());

    // Branch 1: Java runtime (CAS-backed archive download + extraction).
    let java_tracker = cancel_tracker.clone();
    let java_branch = async {
        let _guard = java_tracker.guard(BRANCH_JAVA);
        if let Some(java_info) = java {
            if java_runtime_ready(&game_dir, &java_info.version) {
                java_tracker.emit(
                    BRANCH_JAVA,
                    "java",
                    tr!("Java установлена", "Java встановлено", "Java installed"),
                    false,
                );
                Ok::<_, String>(None)
            } else {
                let java_exe = install_java(state, &game_dir, &java_info, &java_tracker).await?;
                Ok(Some(java_exe))
            }
        } else {
            Ok(None)
        }
    };

    // Branch 2: Native Rust modpack sync (no JVM dependency — starts at t=0!).
    let modpack_tracker = cancel_tracker.clone();
    let modpack_branch = async {
        let _guard = modpack_tracker.guard(BRANCH_MODPACK);
        let pack_total = pack_total;
        if launcher_core::dev::freeze_pack() {
            log::warn!(
                "dev: BLOCKFIELD_DEV_FREEZE_PACK is set, leaving {} untouched",
                game_dir.display()
            );
            modpack_tracker.emit(
                BRANCH_MODPACK,
                "modpack",
                tr!(
                    "Dev: пак заморожен, файлы не трогаем",
                    "Dev: пак заморожено, файли не змінюються",
                    "Dev: pack frozen, files untouched"
                ),
                false,
            );
            return Ok::<_, String>(());
        }
        modpack_tracker.emit(
            BRANCH_MODPACK,
            "modpack",
            tr!(
                "Проверка файлов пака",
                "Перевірка файлів пака",
                "Checking pack files"
            ),
            true,
        );
        let (marker_matches, has_manifest, bad_files) = {
            let (check_data, check_dir, expected_hash) = (
                state.app_data_dir.clone(),
                game_dir.clone(),
                pack.meta.index_hash.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let marker_ok = installed_pack(&check_dir).0 == expected_hash;
                let (has_manifest, bad) =
                    launcher_net::installed_files::pack_check_status(&check_dir, &check_data);
                (marker_ok, has_manifest, bad)
            })
            .await
            .map_err(|e| format!("Pack check task failed: {e}"))?
        };

        if marker_matches && has_manifest && bad_files.is_empty() {
            modpack_tracker.emit(BRANCH_MODPACK, "modpack", pack_installed_status(), false);
            return Ok(());
        }

        if !bad_files.is_empty() {
            let _ = std::fs::remove_file(game_dir.join(INSTALLED_VERSION_FILE));
            modpack_tracker.emit(
                BRANCH_MODPACK,
                "modpack",
                tr!(
                    format!("Восстановление файлов: {}", bad_files.len()),
                    format!("Відновлення файлів: {}", bad_files.len()),
                    format!("Repairing {} files", bad_files.len())
                ),
                true,
            );
        }

        let cancel = state.cancel_flag.clone();
        let (pack_url, installed_meta) = resolve_pack_url_cancelable(&pack, &cancel).await?;
        ensure_compatible_pack_meta(&pack.meta, &installed_meta)?;

        let report = launcher_net::pack_sync::sync_pack(PackSyncOptions {
            game_dir: &game_dir,
            app_data_dir: &state.app_data_dir,
            pack_url: &pack_url,
            expected_version: &installed_meta.version,
            expected_index_hash: &installed_meta.index_hash,
            expected_minecraft: &installed_meta.minecraft,
            expected_loader: installed_meta.loader.as_deref(),
            downloader: &state.downloader,
            on_mirror: pack_mirror_sink(&state.events),
            on_status: modpack_tracker.status_sink(BRANCH_MODPACK),
            on_progress: pack_progress_sink(&state.events),
            force_verify: false,
            total_hold: Some(pack_total),
        })
        .await?;

        log::info!(
            "[download_modpack] native sync complete: files={}, downloaded={}, delta={}, cas_hits={}, small_bundle={}, bytes_dl={}, delta_saved={}, cas_saved={}, pruned={}",
            report.total_files,
            report.downloaded_files,
            report.delta_files,
            report.cas_hits,
            report.used_small_bundle,
            report.bytes_downloaded,
            report.bytes_saved_by_delta,
            report.bytes_saved_by_cas,
            report.pruned_files
        );

        launcher_net::installed_files::write(
            &game_dir.join(INSTALLED_VERSION_FILE),
            format!(
                "{}\n{}\n",
                installed_meta.index_hash, installed_meta.version
            ),
        )
        .map_err(|e| format!("Failed to record installed version: {e}"))?;

        let verify_has_net = report.bytes_downloaded > 0 || state.downloader.grand_total() > 0;
        if !verify_has_net || state.downloader.is_network_done() {
            (state.events)(LauncherEvent::SyncProgress(SyncProgressPayload {
                stage: SyncStage::Apply,
                item: tr!(
                    "Финальная проверка файлов",
                    "Фінальна перевірка файлів",
                    "Final file check"
                )
                .to_string(),
                done: 98,
                total: 100,
                has_network_bytes: verify_has_net,
            }));
        }
        if !pack_files_valid_blocking(state.app_data_dir.clone(), game_dir.clone()).await {
            return Err(
                "Pack files are still damaged after sync. Open Updates to retry, and report the failing files from the log."
                    .to_string(),
            );
        }
        modpack_tracker.emit(BRANCH_MODPACK, "modpack", pack_ready_status(), false);
        Ok(())
    };

    // Branch 3: Fabric loader profile + Minecraft runtime (client/libs/natives/~4,000 assets) at t=0!
    let runtime_tracker = cancel_tracker.clone();
    let runtime_branch = async {
        let _guard = runtime_tracker.guard(BRANCH_RUNTIME);
        let loader_version_id = match &pack.meta.loader {
            Some(loader) => {
                runtime_tracker.emit(
                    BRANCH_RUNTIME,
                    "loader",
                    format!("Fetching Fabric {loader} profile"),
                    true,
                );
                launcher_net::minecraft::ensure_loader_profile(
                    &game_dir,
                    &pack.meta.minecraft,
                    loader,
                )
                .await?;
                runtime_tracker.emit(
                    BRANCH_RUNTIME,
                    "loader",
                    tr!(
                        "Fabric установлен",
                        "Fabric встановлено",
                        "Fabric installed"
                    ),
                    true,
                );
                Some(launcher_net::minecraft::loader_version_id(
                    &pack.meta.minecraft,
                    loader,
                ))
            }
            None => None,
        };
        let plan = launcher_net::minecraft::plan_launch_dependencies(
            &game_dir,
            &pack.meta.minecraft,
            loader_version_id.as_deref(),
        )
        .await?;
        state.downloader.add_grand_total(plan.total_bytes());
        drop(runtime_total);
        if plan.needs_work() {
            let runtime_status = runtime_tracker.status_sink(BRANCH_RUNTIME);
            launcher_net::minecraft::execute_download_plan(
                &state.downloader,
                &runtime_status,
                &plan,
            )
            .await?;
        }
        Ok::<_, String>(())
    };

    // All three branches run concurrently from t=0 on disjoint subdirectories, sharing
    // Downloader's global concurrency semaphore and unified byte progress bar.
    // On any error, signal cancellation to sibling network transfers while awaiting all
    // branches to quiesce so no blocking writer outlives the operation guard.
    let (java_res, modpack_res, runtime_res) = tokio::join!(
        async {
            let res = java_branch.await;
            if res.is_err() {
                state.downloader.cancel();
            }
            res
        },
        async {
            let res = modpack_branch.await;
            if res.is_err() {
                state.downloader.cancel();
            }
            res
        },
        async {
            let res = runtime_branch.await;
            if res.is_err() {
                state.downloader.cancel();
            }
            res
        },
    );

    // Persist the installed Java path even if pack or runtime failed, so retries use it.
    if let Ok(Some(java_exe)) = &java_res {
        let mut cfg = state.config.write().await;
        if adopt_bundled_java(&mut cfg, java_exe) {
            config.java_path = cfg.active().java_path;
            if let Err(error) = launcher_core::config::save_config(&state.app_data_dir, &cfg) {
                log::warn!("Cannot save the installed Java path: {error}");
            }
        }
        log::info!("Java installed: {}", java_exe.display());
        emit_status(
            &state.events,
            "java",
            tr!("Java установлена", "Java встановлено", "Java installed"),
            false,
        );
    }

    java_res?;
    modpack_res?;
    runtime_res?;

    let java_resolved = resolved_java_path(&config);
    if java_missing(&java_resolved, system_java_available) {
        return Err("No Java runtime available for this platform".to_string());
    }

    emit_status(
        &state.events,
        "ready",
        tr!(
            "Игра готова к запуску",
            "Гра готова до запуску",
            "Game is ready to launch"
        ),
        false,
    );
    Ok(())
}

async fn install_java(
    state: &LauncherAppState,
    game_dir: &Path,
    java: &JavaInfo,
    tracker: &ParallelCancelTracker,
) -> Result<PathBuf, String> {
    if java.sha256.len() != 64 || !java.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Java runtime has no valid SHA-256 checksum".to_string());
    }
    let cas_root = launcher_net::cas::cas_root_for(game_dir);
    let extension = if java.url.ends_with(".tar.gz") {
        "tar.gz"
    } else {
        "zip"
    };
    let archive_path = game_dir.join(format!(".java-runtime.{extension}"));

    // Check shared CAS first so installing Workshop after Game extracts Java with 0 network traffic.
    let cached_hit = launcher_net::cas::has_object(&cas_root, &java.sha256, java.size)
        && launcher_net::cas::verify_or_evict(&cas_root, &java.sha256);
    if cached_hit {
        if let Some(obj) = launcher_net::cas::object_path(&cas_root, &java.sha256) {
            log::info!("Using cached Java {} archive from CAS", java.version);
            tracker.emit(
                BRANCH_JAVA,
                "java",
                tr!(
                    "Распаковка Java из кеша",
                    "Розпакування Java з кешу",
                    "Unpacking Java from cache"
                ),
                false,
            );
            let archive_for_extract = archive_path.clone();
            let game_dir_for_extract = game_dir.to_path_buf();
            let version = java.version.clone();
            // Copy/hardlink with the expected extension so `install_java_archive` detects zip vs tar.gz.
            let _ = std::fs::remove_file(&archive_path);
            let staged = std::fs::hard_link(&obj, &archive_path)
                .or_else(|_| std::fs::copy(&obj, &archive_path).map(|_| ()));
            if staged.is_ok() {
                launcher_net::cas::touch(&cas_root, &java.sha256);
                let java_exe = tokio::task::spawn_blocking(move || {
                    super::archive::install_java_archive(
                        &archive_for_extract,
                        &game_dir_for_extract,
                        &version,
                    )
                })
                .await
                .map_err(|e| format!("Java extraction task failed: {e}"))?;
                let _ = std::fs::remove_file(&archive_path);
                return java_exe;
            }
        }
    }

    log::info!("Downloading Java {} for {}", java.version, java.platform);
    tracker.emit(
        BRANCH_JAVA,
        "java",
        tr!(
            format!("Загрузка Java {}", java.version),
            format!("Завантаження Java {}", java.version),
            format!("Downloading Java {}", java.version)
        ),
        true,
    );
    let partial = launcher_net::download::partial_path(&archive_path);
    let digests = state
        .downloader
        .download_partial_resumable(
            &java.url,
            &partial,
            "java-runtime",
            java.size,
            1,
            1,
            true,
            false,
            false,
        )
        .await
        .map_err(|e| format!("Java download failed: {e}"))?;
    let actual_size = std::fs::metadata(&partial)
        .map_err(|e| format!("Java archive metadata error: {e}"))?
        .len();
    if actual_size != java.size {
        let _ = std::fs::remove_file(&partial);
        return Err(format!(
            "Java archive size mismatch: expected {}, got {actual_size}",
            java.size
        ));
    }
    let actual = match digests.sha256 {
        Some(hash) => hash,
        None => {
            Downloader::sha256_file(&partial).map_err(|e| format!("Java checksum error: {e}"))?
        }
    };
    if !actual.eq_ignore_ascii_case(&java.sha256) {
        let _ = std::fs::remove_file(&partial);
        return Err("Java SHA-256 mismatch".to_string());
    }
    // Store archive in shared CAS, then stage to archive_path for extraction.
    if launcher_net::cas::put_from_partial(&cas_root, &partial, &actual).is_ok() {
        match launcher_net::cas::materialize_immutable(&cas_root, &actual, &archive_path) {
            Ok(true) => {}
            Ok(false) => return Err("Java archive is missing from CAS after insertion".to_string()),
            Err(e) => return Err(format!("Failed to stage Java archive: {e}")),
        }
    } else {
        launcher_net::download::activate_partial_with_sha256(
            &partial,
            &archive_path,
            Some(&actual),
        )
        .map_err(|e| format!("Failed to activate Java archive: {e}"))?;
    }
    tracker.emit(
        BRANCH_JAVA,
        "java",
        tr!("Распаковка Java", "Розпакування Java", "Unpacking Java"),
        false,
    );
    let archive_for_extract = archive_path.clone();
    let game_dir_for_extract = game_dir.to_path_buf();
    let version = java.version.clone();
    let java_exe = tokio::task::spawn_blocking(move || {
        super::archive::install_java_archive(&archive_for_extract, &game_dir_for_extract, &version)
    })
    .await
    .map_err(|e| format!("Java extraction task failed: {e}"))?;
    let _ = std::fs::remove_file(&archive_path);
    java_exe
}

pub async fn verify_files(
    state: &LauncherAppState,
    profile: Option<ClientProfile>,
) -> Result<Vec<String>, String> {
    let _operation = state.begin_operation()?;
    if state.game.is_busy() {
        return Err("Close the game before verifying files".to_string());
    }
    let pack = state
        .pack
        .read()
        .await
        .clone()
        .ok_or("Check the modpack first")?;
    let config = {
        let config = state.config.read().await;
        if profile.is_some_and(|profile| profile != config.active_profile) {
            return Err(
                "Профиль изменился. Повторите проверку файлов." // i18n-ignore: internal PROFILE_ERRORS lookup key
                    .into(),
            );
        }
        config.validated_active()?
    };
    require_pack_profile(&pack, config.active_profile)?;
    let game_dir = PathBuf::from(&config.game_dir);
    std::fs::create_dir_all(&game_dir).map_err(|e| e.to_string())?;
    let _tracking = launcher_net::installed_files::begin(&state.app_data_dir, &game_dir)?;
    state.downloader.reset_cancel();
    let cancel = state.cancel_flag.clone();
    let loader = pack.meta.loader.clone();

    let pack_url_fut = async {
        if launcher_core::dev::freeze_pack() {
            Ok::<_, String>((pack.info.pack.clone(), pack.meta.clone()))
        } else {
            let (url, resolved_meta) = resolve_pack_url_cancelable(&pack, &cancel).await?;
            ensure_compatible_pack_meta(&pack.meta, &resolved_meta)?;
            Ok((url, resolved_meta))
        }
    };
    let loader_fut = async {
        if let Some(loader) = &loader {
            launcher_net::minecraft::ensure_loader_profile(&game_dir, &pack.meta.minecraft, loader)
                .await?;
        }
        Ok::<_, String>(())
    };
    let ((pack_url, resolved_meta), (), ()) = tokio::try_join!(
        pack_url_fut,
        loader_fut,
        launcher_net::minecraft::heal_runtime_manifests(&game_dir, &pack.meta.minecraft),
    )?;

    let loader_id = loader
        .as_ref()
        .map(|loader| launcher_net::minecraft::loader_version_id(&pack.meta.minecraft, loader));
    let loader_id = loader_id
        .as_deref()
        .filter(|id| launcher_net::minecraft::loader_profile_exists(&game_dir, id));

    // Force-verify modpack files (ignoring mtime cache + self-healing CAS) in parallel
    // with runtime file verification on disjoint directories.
    let pack_verify_task = async {
        if launcher_core::dev::freeze_pack() {
            return Ok::<_, String>(Vec::<String>::new());
        }
        let dir_for_check = game_dir.clone();
        let data_for_check = state.app_data_dir.clone();
        let (_, bad_pack) = tokio::task::spawn_blocking(move || {
            launcher_net::pack_sync::check_installed_pack(&dir_for_check, &data_for_check, true)
        })
        .await
        .map_err(|e| format!("Pack verify task failed: {e}"))?;

        launcher_net::pack_sync::sync_pack(PackSyncOptions {
            game_dir: &game_dir,
            app_data_dir: &state.app_data_dir,
            pack_url: &pack_url,
            expected_version: &resolved_meta.version,
            expected_index_hash: &resolved_meta.index_hash,
            expected_minecraft: &resolved_meta.minecraft,
            expected_loader: resolved_meta.loader.as_deref(),
            downloader: &state.downloader,
            on_mirror: pack_mirror_sink(&state.events),
            on_status: pack_status_sink(&state.events),
            on_progress: pack_progress_sink(&state.events),
            force_verify: true,
            total_hold: Some(state.downloader.hold_total()),
        })
        .await?;

        launcher_net::installed_files::write(
            &game_dir.join(INSTALLED_VERSION_FILE),
            format!("{}\n{}\n", resolved_meta.index_hash, resolved_meta.version),
        )
        .map_err(|e| format!("Failed to record installed version: {e}"))?;

        Ok(bad_pack)
    };

    let minecraft = pack.meta.minecraft.clone();
    let loader_id_owned = loader_id.map(String::from);
    let dir_runtime = game_dir.clone();
    let runtime_verify_task = async {
        tokio::task::spawn_blocking(move || {
            launcher_net::minecraft::heal_corrupt_runtime_files(
                &dir_runtime,
                &minecraft,
                loader_id_owned.as_deref(),
            )
        })
        .await
        .map_err(|e| format!("Verification task failed: {e}"))?
    };

    // Wait for both tasks to quiesce before releasing the operation guard so the blocking
    // runtime healer cannot keep deleting files after an early pack sync error.
    let (pack_res, runtime_res) = tokio::join!(pack_verify_task, runtime_verify_task);
    let repaired_pack = pack_res?;
    let corrupt_runtime = runtime_res?;

    let needs_runtime_download = if !corrupt_runtime.is_empty() {
        true
    } else {
        let dir = game_dir.clone();
        let mc = pack.meta.minecraft.clone();
        let lid = loader_id.map(String::from);
        !tokio::task::spawn_blocking(move || {
            launcher_net::minecraft::has_launch_dependencies(&dir, &mc, lid.as_deref())
        })
        .await
        .unwrap_or(false)
    };
    if needs_runtime_download {
        let runtime_status = minecraft_status_sink(&state.events);
        launcher_net::minecraft::ensure_launch_dependencies(
            &state.downloader,
            &runtime_status,
            &game_dir,
            &pack.meta.minecraft,
            loader_id,
        )
        .await?;
    }

    let mut healed = repaired_pack;
    healed.extend(
        corrupt_runtime
            .iter()
            .map(|path| path.to_string_lossy().to_string()),
    );
    Ok(healed)
}

pub async fn cancel_download(state: &LauncherAppState) -> Result<(), String> {
    // Use the atomic flag directly — no mutex, works even during active downloads.
    state.cancel_flag.store(true, Ordering::SeqCst);
    log::info!("Download cancel requested from frontend");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_state;
    use super::*;
    use launcher_core::config::LauncherConfig;

    #[test]
    fn mirror_payload_matches_todays_download_mirror_json() {
        let with_speed = DownloadMirrorPayload {
            name: "Gcore CDN".to_string(),
            speed: Some("12.3".to_string()),
        };
        assert_eq!(
            serde_json::to_string(&with_speed).unwrap(),
            r#"{"name":"Gcore CDN","speed":"12.3"}"#
        );
        let without_speed = DownloadMirrorPayload {
            name: "Cloudflare R2".to_string(),
            speed: None,
        };
        assert_eq!(
            serde_json::to_string(&without_speed).unwrap(),
            r#"{"name":"Cloudflare R2","speed":null}"#
        );
    }

    #[test]
    fn pack_phase_skips_only_when_marker_current_and_files_verify() {
        let root = std::env::temp_dir().join(format!(
            "blockfield-pack-phase-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data = root.join("app-data");
        let game = root.join("game");
        std::fs::create_dir_all(game.join("mods")).unwrap();
        assert!(!pack_phase_complete(&data, &game, "abc"));
        std::fs::write(game.join(INSTALLED_VERSION_FILE), "abc\n1.0\n").unwrap();
        assert!(!pack_phase_complete(&data, &game, "abc"));
        let good = game.join("mods/a.jar");
        std::fs::write(&good, b"correct-bytes!").unwrap();
        std::fs::write(
            game.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "a": {
                    "cachedLocation": "mods/a.jar",
                    "hash": {
                        "type": "sha256",
                        "value": Downloader::sha256_file(&good).unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        assert!(pack_phase_complete(&data, &game, "abc"));
        assert!(pack_phase_complete(&data, &game, "abc"));
        std::fs::remove_dir_all(&data).unwrap();
        std::fs::write(&good, b"corrupt-bytes!").unwrap();
        assert!(!pack_phase_complete(&data, &game, "abc"));
        std::fs::write(&good, b"correct-bytes!").unwrap();
        assert!(!pack_phase_complete(&data, &game, "other"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn blocking_pack_check_reports_corrupt_files() {
        let root = std::env::temp_dir().join(format!(
            "blockfield-pack-blocking-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data = root.join("app-data");
        let game = root.join("game");
        std::fs::create_dir_all(game.join("mods")).unwrap();
        let file = game.join("mods/a.jar");
        std::fs::write(&file, b"correct-bytes!").unwrap();
        std::fs::write(
            game.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "a": {
                    "cachedLocation": "mods/a.jar",
                    "hash": {
                        "type": "sha256",
                        "value": Downloader::sha256_file(&file).unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        let run = |data: PathBuf, game: PathBuf| pack_files_valid_blocking(data, game);
        let block_on = |future| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(future)
        };
        assert!(block_on(run(data.clone(), game.clone())));
        std::fs::write(&file, b"corrupt-bytes!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        assert!(!block_on(run(data.clone(), game.clone())));
        std::fs::remove_file(&file).unwrap();
        assert!(!block_on(run(data.clone(), game.clone())));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cancel_sets_flag_and_busy_download_fails_fast_without_network() {
        let dir = std::env::temp_dir().join(format!(
            "blockfield-install-gate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state = test_state(dir.clone(), LauncherConfig::default());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _guard = state.operation.try_lock().expect("gate starts free");
                assert_eq!(
                    download_modpack(&state).await.unwrap_err(),
                    "Another launcher operation is in progress"
                );
                drop(_guard);
                cancel_download(&state).await.unwrap();
                assert!(state.cancel_flag.load(Ordering::SeqCst));
            });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ensure_compatible_pack_meta_rejects_minecraft_or_loader_mismatch() {
        let base = PackMeta {
            version: "2.0.0".to_string(),
            minecraft: "1.21.1".to_string(),
            loader: Some("0.16.9".to_string()),
            index_hash: "aaa".to_string(),
        };
        let same_runtime_new_index = PackMeta {
            version: "2.0.1".to_string(),
            index_hash: "bbb".to_string(),
            ..base.clone()
        };
        assert!(ensure_compatible_pack_meta(&base, &same_runtime_new_index).is_ok());

        let diff_mc = PackMeta {
            minecraft: "1.21.4".to_string(),
            ..base.clone()
        };
        assert!(ensure_compatible_pack_meta(&base, &diff_mc).is_err());

        let diff_loader = PackMeta {
            loader: Some("0.16.10".to_string()),
            ..base.clone()
        };
        assert!(ensure_compatible_pack_meta(&base, &diff_loader).is_err());
    }

    #[test]
    fn resolve_with_cancel_aborts_pending_resolution() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let flag = std::sync::Arc::new(AtomicBool::new(true));
        let immediate = rt.block_on(resolve_with_cancel(&flag, async {
            Ok::<_, String>("should-not-win")
        }));
        assert_eq!(immediate.unwrap_err(), "Download cancelled");

        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let trigger = flag.clone();
        let started = std::time::Instant::now();
        let res = rt.block_on(async move {
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                trigger.store(true, Ordering::SeqCst);
            });
            resolve_with_cancel(&flag, std::future::pending::<Result<(), String>>()).await
        });
        assert_eq!(res.unwrap_err(), "Download cancelled");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn parallel_cancel_tracker_keeps_cancelable_while_any_branch_is_cancellable() {
        let recorded = Arc::new(std::sync::Mutex::new(Vec::<(String, bool)>::new()));
        let recorded_sink = recorded.clone();
        let events: EventSink = Arc::new(move |event| {
            if let LauncherEvent::Status(payload) = event {
                recorded_sink
                    .lock()
                    .unwrap()
                    .push((payload.phase.to_string(), payload.cancelable));
            }
        });
        let tracker = ParallelCancelTracker::new(events);
        let _java_guard = tracker.guard(BRANCH_JAVA);
        let runtime_guard = tracker.guard(BRANCH_RUNTIME);
        {
            let _modpack_guard = tracker.guard(BRANCH_MODPACK);
            // Runtime starts downloading -> cancellable.
            tracker.emit(BRANCH_RUNTIME, "runtime", "Загрузка Minecraft", true);
            // Modpack hits frozen-pack (cancelable=false) while runtime is downloading -> stays true.
            tracker.emit(
                BRANCH_MODPACK,
                "modpack",
                "Dev: пак заморожен, файлы не трогаем",
                false,
            );
        }
        // Java enters non-cancellable extraction while runtime is still downloading -> stays true.
        tracker.emit(BRANCH_JAVA, "java", "Распаковка Java", false);
        // Runtime finishes (guard dropped) with NO subsequent status event -> tracker automatically
        // re-emits the active Java extraction status with cancelable=false!
        drop(runtime_guard);

        let log = recorded.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                ("runtime".to_string(), true),
                ("modpack".to_string(), true),
                ("java".to_string(), true),
                ("java".to_string(), false),
            ]
        );
    }
}
