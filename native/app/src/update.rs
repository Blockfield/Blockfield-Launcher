//! Update-screen operations: pack sync (nav screen) + launcher self-update
//! (settings launcher tab). Fixtures drive a deterministic local state
//! machine; the Core backend runs the real check → download → verify sequence
//! (same install/launch ops as the main screen) and reports back on the UI
//! thread. The launcher panel runs the real signed self-update backend
//! (`self_update` below, same release channel and pinned key as the Tauri
//! updater); fixtures only stand in for Layer-1 goldens.

use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use launcher_app::{
    DownloadMirrorPayload, LauncherAppState, LauncherStatusPayload, SyncProgressPayload,
    VersionCheckResult,
    ops::{install, launch, pack_check},
};
use launcher_core::{
    errors::{ErrorContext, friendly_error},
    game::{GamePhase, GameStatus},
};
use launcher_net::{
    download::{DownloadProgressPayload, ProgressUnit},
    minecraft,
    pack_sync::SyncStage,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::runtime::Handle;

use crate::{
    AppWindow, LauncherUpdateData, UpdateData, UpdateLogLine,
    transfer::{self, Transfer, TransferLabel},
    units,
};
use launcher_core::tr;

/// Error key from the installer branch; the panel shows [`unsupported_install_message`].
const UNSUPPORTED_INSTALL_MSG: &str = "UNSUPPORTED_INSTALL";

fn unsupported_install_message() -> &'static str {
    tr!(
        "Эта установка не поддерживает встроенное обновление.",
        "Це встановлення не підтримує вбудоване оновлення.",
        "This install doesn't support built-in updates."
    )
}
const MAX_LOG_LINES: usize = 50;

const NETWORK_START: f32 = 5.0;
const NETWORK_END: f32 = 97.0;

/// Strictly monotonic weighted progress model for `UpdateScreen`:
/// - Prepare (manifest, mirrors, disk scan, chunk index, delta plan): 0–5% (or 0–65% with 0 wire bytes).
/// - Network download: 5–97% (never decreases even when parallel branches expand `grand_total`).
/// - Apply (bundle extraction, delta assembly, pruning, state save, verification): 97–99% (or 65–99% with 0 wire bytes).
/// - Completion sets 100%.
#[derive(Default)]
struct WeightedProgress {
    high_water: f32,
    network_active: bool,
    apply_base: Option<f32>,
    transfer: Transfer,
}

impl WeightedProgress {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn on_local_stage(
        &mut self,
        stage: SyncStage,
        done: usize,
        total: usize,
        has_network_bytes: bool,
    ) -> (f32, bool) {
        let frac = if total > 0 {
            (done as f64 / total as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let target = match stage {
            SyncStage::Prepare => {
                let ceiling = if has_network_bytes {
                    NETWORK_START
                } else {
                    65.0
                };
                ceiling * frac as f32
            }
            SyncStage::Apply => {
                self.network_active = false;
                let base = *self.apply_base.get_or_insert_with(|| {
                    if has_network_bytes {
                        self.high_water.max(NETWORK_END)
                    } else if self.high_water >= 60.0 {
                        self.high_water.max(65.0)
                    } else {
                        self.high_water
                    }
                });
                base + ((99.0 - base).max(0.0) * frac as f32)
            }
        };
        self.high_water = self.high_water.max(target.clamp(0.0, 99.5));
        (self.high_water, !self.network_active)
    }

    fn on_network(&mut self, frac: f64) -> f32 {
        self.network_active = true;
        let span = NETWORK_END - NETWORK_START;
        let target = NETWORK_START + span * frac.clamp(0.0, 1.0) as f32;
        self.high_water = self.high_water.max(target);
        self.high_water
    }

    fn on_transfer(&mut self, progress: &DownloadProgressPayload, now: Instant) -> f32 {
        self.transfer.record(
            progress.total_bytes_downloaded,
            progress.total_bytes_all,
            progress.total_known,
            progress.network_bytes,
            now,
        );
        if self.transfer.total_known {
            self.on_network(self.transfer.downloaded as f64 / self.transfer.total as f64)
        } else {
            self.network_active = true;
            self.high_water
        }
    }
}

fn weighted_progress() -> &'static Mutex<WeightedProgress> {
    static WEIGHTED: OnceLock<Mutex<WeightedProgress>> = OnceLock::new();
    WEIGHTED.get_or_init(|| Mutex::new(WeightedProgress::default()))
}

fn lock_weighted_progress() -> std::sync::MutexGuard<'static, WeightedProgress> {
    weighted_progress()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn reset_weighted_progress() {
    lock_weighted_progress().reset();
}

/// Process-level flag indicating `UpdateScreen` owns the active sync or launch
/// (`UpdateScreen.tsx` only subscribes to `Status`/`DownloadProgress`/`DownloadMirror`
/// while its own `run()` or `handleLaunch()` is active).
fn active_run() -> &'static AtomicBool {
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    &ACTIVE
}

/// RAII guard marking `UpdateScreen` as the active event consumer.
pub struct ActiveRunGuard(());

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        active_run().store(false, Ordering::SeqCst);
        reset_weighted_progress();
    }
}

/// Enter an active `UpdateScreen` sync/launch run until the returned guard drops.
pub fn enter_active_run() -> ActiveRunGuard {
    reset_weighted_progress();
    active_run().store(true, Ordering::SeqCst);
    ActiveRunGuard(())
}

/// Mirrors Tauri `updatesVisited` (`App.tsx:87,121`), reset on profile switch,
/// settings save, or a background probe detecting a newer remote pack.
fn visited_flag() -> &'static AtomicBool {
    static VISITED: AtomicBool = AtomicBool::new(false);
    &VISITED
}

/// Last remote pack version synced by `UpdateScreen` (`UpdateScreen.tsx:136`).
fn synced_remote_version() -> &'static Mutex<Option<String>> {
    static REMOTE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    REMOTE.get_or_init(|| Mutex::new(None))
}

#[derive(Default)]
struct MirrorState {
    manifest_mirror: String,
    installer_mirror: Option<(String, Option<String>)>,
}

fn mirror_state() -> &'static Mutex<MirrorState> {
    static MIRROR: OnceLock<Mutex<MirrorState>> = OnceLock::new();
    MIRROR.get_or_init(|| Mutex::new(MirrorState::default()))
}

/// Remote version whose download the player cancelled or that failed: only the
/// button or a newer version may start it again.
fn stopped_download() -> &'static Mutex<Option<String>> {
    static STOPPED: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    STOPPED.get_or_init(|| Mutex::new(None))
}

fn remember_stopped_download(remote_version: String) {
    *stopped_download().lock().unwrap_or_else(|e| e.into_inner()) = Some(remote_version);
}

fn forget_stopped_download() {
    *stopped_download().lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn download_was_stopped(remote_version: &str) -> bool {
    stopped_download()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_deref()
        == Some(remote_version)
}

pub(crate) fn cancelled_message() -> &'static str {
    tr!(
        "Скачанные файлы сохранены.",
        "Завантажені файли збережено.",
        "Downloaded files are kept."
    )
}

fn clear_launch_error(data: &mut UpdateData) {
    data.launch_failed = false;
    data.error = "".into();
    data.error_raw = "".into();
}

fn launchable(data: &UpdateData) -> bool {
    matches!(data.phase.as_str(), "complete" | "uptodate")
        || (data.phase == "error" && data.launch_failed)
}

fn reset_mirror_state() {
    *mirror_state().lock().unwrap_or_else(|e| e.into_inner()) = MirrorState::default();
}

/// Tauri `ErrorDetail` parity: the panel shows the friendly message, the raw
/// backend text stays behind the "Подробности" spoiler. User-facing notes
/// (cancel, busy guards) have no raw and keep `error_raw` empty.
fn set_update_error(data: &mut UpdateData, raw: String, context: ErrorContext) {
    let friendly = friendly_error(&raw, context);
    data.error = friendly.message.into();
    data.error_raw = friendly.raw.into();
}

fn set_panel_error(data: &mut LauncherUpdateData, raw: String) {
    if raw.contains(UNSUPPORTED_INSTALL_MSG) {
        data.error = unsupported_install_message().into();
        data.error_raw = "".into();
        return;
    }
    let friendly = friendly_error(&raw, ErrorContext::LauncherUpdate);
    data.error = friendly.message.into();
    data.error_raw = friendly.raw.into();
}

/// Tauri `Shell.tsx` footer `updateLabel` parity: mirrors the launcher
/// self-update panel phase into the Shell footer button.
pub fn footer_update_label(data: &LauncherUpdateData) -> String {
    if data.installed {
        return tr!("Перезапустить", "Перезапустити", "Restart").into();
    }
    match data.phase.as_str() {
        "available" => tr!(
            format!("Доступна {}", data.update_version),
            format!("Доступна {}", data.update_version),
            format!("{} available", data.update_version)
        ),
        "downloading" => {
            if data.has_total {
                tr!(
                    format!("Загрузка {}%", data.percent.clamp(0, 100)),
                    format!("Завантаження {}%", data.percent.clamp(0, 100)),
                    format!("Downloading {}%", data.percent.clamp(0, 100))
                )
            } else {
                tr!("Загрузка…", "Завантаження…", "Downloading…").into()
            }
        }
        "checking" => tr!("Проверка…", "Перевірка…", "Checking…").into(),
        "verifying" => tr!(
            "Проверка подписи…",
            "Перевірка підпису…",
            "Verifying signature…"
        )
        .into(),
        "installing" => tr!("Установка…", "Встановлення…", "Installing…").into(),
        "error" => tr!("Ошибка обновления", "Помилка оновлення", "Update failed").into(),
        _ => String::new(),
    }
}

fn set_launcher_data(app: &AppWindow, data: LauncherUpdateData) {
    let label = footer_update_label(&data);
    app.set_launcher_update_data(data);
    app.set_update_label(label.into());
}

fn log_line(ts: &str, msg: &str, tone: i32) -> UpdateLogLine {
    UpdateLogLine {
        ts: ts.into(),
        msg: msg.into(),
        tone,
    }
}

fn log(lines: &[(&str, &str, i32)]) -> ModelRc<UpdateLogLine> {
    ModelRc::new(VecModel::from(
        lines
            .iter()
            .map(|(ts, msg, tone)| log_line(ts, msg, *tone))
            .collect::<Vec<_>>(),
    ))
}

fn append_log(data: &mut UpdateData, ts: &str, msg: &str, tone: i32) {
    let mut lines: Vec<UpdateLogLine> = data.log.iter().collect();
    if lines.len() >= MAX_LOG_LINES {
        let drop_count = lines.len() + 1 - MAX_LOG_LINES;
        lines.drain(0..drop_count);
    }
    lines.push(log_line(ts, msg, tone));
    data.log = ModelRc::new(VecModel::from(lines));
}

/// Forward `LauncherEvent::GameStatus` into `UpdateData` (`UpdateScreen.tsx` parity).
pub(crate) fn apply_game_status(app: &AppWindow, status: &GameStatus) {
    let mut data = app.get_update_data();
    data.game_phase = match status.phase {
        GamePhase::Idle => "idle",
        GamePhase::Launching => "launching",
        GamePhase::Running => "running",
        GamePhase::Finishing => "finishing",
    }
    .into();
    data.game_label = match status.phase {
        GamePhase::Idle => tr!("ИГРАТЬ", "ГРАТИ", "PLAY"),
        GamePhase::Launching => tr!("ЗАПУСК", "ЗАПУСК", "LAUNCHING"),
        GamePhase::Running => tr!("В ИГРЕ", "У ГРІ", "IN GAME"),
        GamePhase::Finishing => tr!("ЗАВЕРШЕНИЕ", "ЗАВЕРШЕННЯ", "FINISHING"),
    }
    .into();
    data.game_sub = match status.phase {
        GamePhase::Idle => "",
        GamePhase::Running => tr!("Игра запущена", "Гру запущено", "Game is running"),
        GamePhase::Launching | GamePhase::Finishing => tr!(
            "Дождись завершения",
            "Дочекайся завершення",
            "Wait until it finishes"
        ),
    }
    .into();
    app.set_update_data(data);
}

/// Forward `LauncherEvent::Status` into `UpdateData` (`UpdateScreen.tsx:applyBackendStatus` parity).
pub(crate) fn apply_status(app: &AppWindow, status: &LauncherStatusPayload) {
    if !active_run().load(Ordering::Acquire) {
        return;
    }
    let mut data = app.get_update_data();
    data.status_message = status.message.clone().into();
    data.can_cancel = status.cancelable;
    let tone = if status.phase == "ready" { 0 } else { 1 };
    let ts = stamp();
    append_log(&mut data, &ts, &status.message, tone);
    // Keep the active download mirror visible while parallel install phases run
    // (`java`, `loader`, `modpack`, `runtime`); only restore the manifest host on `ready`/`launch`.
    if matches!(status.phase, "ready" | "launch") {
        let manifest = {
            let mut state = mirror_state().lock().unwrap_or_else(|e| e.into_inner());
            state.installer_mirror = None;
            state.manifest_mirror.clone()
        };
        if !manifest.is_empty() {
            data.mirror_name = manifest.into();
        }
        data.mirror_speed = "".into();
    }
    match status.phase {
        "setup" | "java" | "loader" | "prune" | "modpack" => {
            data.phase = "downloading".into();
            if status.phase == "modpack"
                && (status.message == launcher_app::ops::install::pack_ready_status()
                    || status.message == launcher_app::ops::install::pack_installed_status())
            {
                data.step1 = 2;
            } else if data.step1 == 0 {
                data.step1 = 1;
            }
        }
        "runtime" => {
            data.phase = "downloading".into();
            data.step2 = 1;
        }
        "ready" => {
            data.can_cancel = false;
            data.step1 = 2;
            data.step2 = 2;
        }
        "launch" => {
            data.phase = "launching".into();
            data.can_cancel = false;
            data.step1 = 2;
            data.step2 = 2;
            data.step3 = 1;
        }
        _ => {}
    }
    app.set_update_data(data);
}

/// Forward `LauncherEvent::DownloadMirror` into `UpdateData` (`UpdateScreen.tsx:applyMirror` parity).
pub(crate) fn apply_mirror(app: &AppWindow, mirror: &DownloadMirrorPayload) {
    if !active_run().load(Ordering::Acquire) {
        return;
    }
    let speed_label = mirror
        .speed
        .as_deref()
        .map(str::trim)
        .filter(|speed| !speed.is_empty())
        .map(units::mirror_speed);
    let display_name = {
        let mut state = mirror_state().lock().unwrap_or_else(|e| e.into_inner());
        state.installer_mirror = Some((mirror.name.clone(), speed_label.clone()));
        if !mirror.name.is_empty() {
            mirror.name.clone()
        } else {
            state.manifest_mirror.clone()
        }
    };
    let mut data = app.get_update_data();
    if !display_name.is_empty() {
        data.mirror_name = display_name.into();
    }
    data.mirror_status = tr!("ОНЛАЙН", "ОНЛАЙН", "ONLINE").into();
    data.mirror_speed = speed_label.unwrap_or_default().into();
    data.mirror_bad = false;
    app.set_update_data(data);
}

/// Forward `LauncherEvent::SyncProgress` (local Prepare/Apply steps) into `UpdateData`.
pub(crate) fn apply_sync_progress(app: &AppWindow, progress: &SyncProgressPayload) {
    if !active_run().load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();
    let mut data = app.get_update_data();
    data.progress_unit = "bytes".into();
    {
        let mut tracker = lock_weighted_progress();
        let (pct, local_stats) = tracker.on_local_stage(
            progress.stage,
            progress.done,
            progress.total,
            progress.has_network_bytes,
        );
        data.progress = pct;
        if local_stats {
            let transfer = &mut tracker.transfer;
            if !progress.item.is_empty() {
                transfer.label.offer(TransferLabel {
                    file: progress.item.clone(),
                    source: None,
                });
            }
            let stopped = std::mem::take(&mut transfer.active);
            if !transfer.has_bytes() {
                data.downloaded = "—".into();
                data.total = "".into();
                data.remaining = "—".into();
            }
            show_transfer(&mut data, transfer, now, stopped);
        }
    }
    app.set_update_data(data);
    keep_figures_live(app);
}

/// Forward `LauncherEvent::DownloadProgress` into `UpdateData` (`UpdateScreen.tsx:applyProgress` parity).
pub(crate) fn apply_progress(app: &AppWindow, progress: &DownloadProgressPayload) {
    if !active_run().load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();
    let mut data = app.get_update_data();
    if progress.file_count > 0 {
        data.file_index = progress.file_index.min(i32::MAX as usize) as i32;
        data.file_count = progress.file_count.min(i32::MAX as usize) as i32;
    }
    {
        let mut tracker = lock_weighted_progress();
        if !progress.file_path.is_empty() {
            let source = progress
                .source
                .as_deref()
                .map(str::trim)
                .filter(|source| !source.is_empty())
                .map(str::to_owned);
            tracker.transfer.label.offer(TransferLabel {
                file: progress.file_path.clone(),
                source,
            });
        }
        match progress.unit {
            ProgressUnit::Files => {
                data.progress_unit = "files".into();
                data.downloaded = "—".into();
                data.total = "".into();
                data.speed = "—".into();
                data.remaining = progress
                    .file_count
                    .saturating_sub(progress.file_index)
                    .to_string()
                    .into();
                let frac = progress.file_index as f64 / progress.file_count.max(1) as f64;
                data.progress = tracker.on_network(frac);
            }
            ProgressUnit::Bytes => {
                data.progress_unit = "bytes".into();
                data.progress = tracker.on_transfer(progress, now);
                let finished = tracker.transfer.finished();
                show_transfer(&mut data, &mut tracker.transfer, now, finished);
            }
        }
    }
    app.set_update_data(data);
    keep_figures_live(app);
}

/// Write the transfer figures into the screen data, at most once per refresh interval.
fn show_transfer(data: &mut UpdateData, transfer: &mut Transfer, now: Instant, force: bool) {
    if !transfer.take_refresh(now, force) {
        return;
    }
    if let Some(label) = transfer.label.current(now) {
        data.current_file = label.file.clone().into();
        if let Some(source) = label.source.as_deref() {
            show_source(data, source);
        }
    }
    if transfer.has_bytes() {
        let whole = transfer.total;
        data.downloaded = units::size_of(transfer.downloaded, whole).into();
        data.total = if transfer.total_known {
            units::size(whole).into()
        } else {
            "".into()
        };
        data.remaining = transfer
            .remaining()
            .map_or_else(|| "—".into(), |left| units::size_left(left, whole))
            .into();
    }
    data.speed = match transfer.bytes_per_sec(now) {
        Some(speed) => {
            data.mirror_speed = "".into();
            units::speed(speed).into()
        }
        None => "—".into(),
    };
}

fn show_source(data: &mut UpdateData, source: &str) {
    data.mirror_name = source.into();
    data.mirror_status = tr!("ОНЛАЙН", "ОНЛАЙН", "ONLINE").into();
    data.mirror_bad = false;
    let same_probed = mirror_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .installer_mirror
        .as_ref()
        .is_some_and(|(name, _)| name == source);
    if !same_probed {
        data.mirror_speed = "".into();
    }
}

/// Refresh the figures on a timer too, so a stalled download shows a falling speed
/// instead of the last good one.
fn keep_figures_live(app: &AppWindow) {
    thread_local! {
        static TICKER: slint::Timer = slint::Timer::default();
    }
    TICKER.with(|ticker| {
        if ticker.running() {
            return;
        }
        let weak = app.as_weak();
        ticker.start(slint::TimerMode::Repeated, transfer::REFRESH, move || {
            let app = weak
                .upgrade()
                .filter(|_| active_run().load(Ordering::Acquire));
            match app {
                Some(app) => refresh_figures(&app, Instant::now()),
                None => TICKER.with(slint::Timer::stop),
            }
        });
    });
}

fn refresh_figures(app: &AppWindow, now: Instant) {
    let mut data = app.get_update_data();
    if !matches!(data.phase.as_str(), "downloading" | "launching") || data.progress_unit == "files"
    {
        return;
    }
    show_transfer(
        &mut data,
        &mut lock_weighted_progress().transfer,
        now,
        false,
    );
    app.set_update_data(data);
}

/// Reset `UpdateScreen`'s first-visit state and stale patch after a profile
/// switch or Settings save (`App.tsx:121` `setUpdatesVisited(false)` parity).
pub(crate) fn invalidate_sync(app: &AppWindow) {
    if active_run().load(Ordering::Acquire) {
        return;
    }
    visited_flag().store(false, Ordering::SeqCst);
    *synced_remote_version()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    forget_stopped_download();
    reset_mirror_state();
    let mut data = app.get_update_data();
    data.patch = tr!("ПАТЧ …", "ПАТЧ …", "PATCH …").into();
    app.set_update_data(data);
}

/// Sync the shared remote patch version from MainScreen/probe checks into
/// `UpdateScreen`, resyncing an idle `UpdateScreen` (or resetting `visited`
/// off-tab) when the remote version changes or an update is needed
/// (`UpdateScreen.tsx:430-440` parity).
pub(crate) fn apply_version_patch(app: &AppWindow, version: &VersionCheckResult) {
    if !version.remote_version.is_empty() {
        let mut data = app.get_update_data();
        data.patch = tr!(
            format!("ПАТЧ {}", version.remote_version),
            format!("ПАТЧ {}", version.remote_version),
            format!("PATCH {}", version.remote_version)
        )
        .into();
        app.set_update_data(data);
    }
    if !visited_flag().load(Ordering::Acquire) || active_run().load(Ordering::Acquire) {
        return;
    }
    let remote_changed = {
        let prev = synced_remote_version()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prev.as_deref()
            .is_some_and(|r| !version.remote_version.is_empty() && r != version.remote_version)
    };
    let stale = version.needs_update || !version.java_ok || !version.loader_ok || remote_changed;
    if !stale || download_was_stopped(&version.remote_version) {
        return;
    }
    let idle = app.get_main_data().phase == "idle" && !app.get_update_data().launching;
    if app.get_active() == 1 && idle {
        if !version.remote_version.is_empty() {
            *synced_remote_version()
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(version.remote_version.clone());
        }
        app.invoke_update_retry();
    } else {
        visited_flag().store(false, Ordering::SeqCst);
    }
}

/// Fixture state machine: each callback moves to the next deterministic
/// state, mirroring the Tauri UpdateScreen/LauncherUpdatePanel transitions.
#[cfg(feature = "harness")]
pub fn attach_fixtures(app: &AppWindow) {
    let weak = app.as_weak();
    app.on_update_retry(move || {
        if let Some(app) = weak.upgrade() {
            // Tauri handleRetry: reset to checking with fresh steps.
            let mut data = app.get_update_data();
            data.phase = "checking".into();
            data.status_message = "".into();
            data.can_cancel = false;
            data.progress = 0.0;
            data.error = "".into();
            data.error_raw = "".into();
            data.launching = false;
            data.launch_failed = false;
            data.step0 = 1;
            data.step1 = 0;
            data.step2 = 0;
            data.step3 = 0;
            // Fixture retry reset: deterministic golden line (real runs stamp
            // the local time in reset_for_run instead).
            data.log = crate::fixtures::checking_log();
            app.set_update_data(data);
        }
    });
    let weak = app.as_weak();
    app.on_update_cancel(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_update_data();
            if data.phase != "downloading" || !data.can_cancel {
                return;
            }
            data.phase = "cancelled".into();
            data.can_cancel = false;
            data.error = cancelled_message().into();
            data.error_raw = "".into();
            data.log = crate::fixtures::cancelled_log();
            app.set_update_data(data);
        }
    });
    let weak = app.as_weak();
    app.on_update_launch(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_update_data();
            if !launchable(&data) || crate::unsaved::defer_update_launch(&app) {
                return;
            }
            data.launching = true;
            clear_launch_error(&mut data);
            data.phase = "launching".into();
            data.status_message = tr!("ЗАПУСК", "ЗАПУСК", "LAUNCHING").into();
            data.step3 = 1;
            app.set_update_data(data);
        }
    });
    let weak = app.as_weak();
    app.on_launcher_check(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_launcher_update_data();
            if data.phase == "checking"
                || data.phase == "downloading"
                || data.phase == "verifying"
                || data.phase == "installing"
                || data.phase == "restarting"
            {
                return;
            }
            if data.update_version.is_empty() {
                set_panel_phase(&mut data, "current");
            } else {
                set_panel_phase(&mut data, "available");
            }
            set_launcher_data(&app, data);
        }
    });
    let weak = app.as_weak();
    app.on_launcher_install(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_launcher_update_data();
            if data.update_version.is_empty() || data.installed {
                return;
            }
            set_panel_phase(&mut data, "installed");
            data.installed = true;
            set_launcher_data(&app, data);
        }
    });
    let weak = app.as_weak();
    app.on_launcher_restart(move || {
        if let Some(app) = weak.upgrade() {
            let mut data = app.get_launcher_update_data();
            if !data.installed {
                return;
            }
            // Fixture backend cannot relaunch the process; record the intent.
            set_panel_phase(&mut data, "restarting");
            set_launcher_data(&app, data);
        }
    });
    let weak = app.as_weak();
    app.on_open_updates(move |_auto_launch| {
        if let Some(app) = weak.upgrade() {
            app.invoke_navigate(1);
        }
    });
}

/// Core backend: pack sync runs the real check → download → verify sequence
/// (same install/launch ops as the main screen deploy); cancel reuses the
/// real installer call. The launcher panel runs the real signed self-update
/// backend from the same task: check → download → verify → install with
/// progress, then restart (Tauri `launcher-update.ts` flow, same phases).
pub fn attach_core(app: &AppWindow, state: Arc<LauncherAppState>, handle: Handle) {
    // Mirrors the Tauri `runningRef`: one pack-sync or launch run at a time.
    let busy = Arc::new(AtomicBool::new(false));
    // Mirrors the Tauri `cancelledRef`: labels a failed download as a cancel.
    let cancel_requested = Arc::new(AtomicBool::new(false));
    // Fresh session resets first-visit and synced-version state.
    visited_flag().store(false, Ordering::SeqCst);
    *synced_remote_version()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    forget_stopped_download();
    reset_mirror_state();
    // Mirrors Tauri `autoLaunchRequest`: Play-triggered routing launches once sync finishes.
    let auto_launch = Arc::new(AtomicBool::new(false));
    // Launcher self-update staging (check result + in-flight guard), shared by
    // its three panel callbacks like the TS `pending` guard. Cloned up front:
    // the pack-sync launch callback below moves `handle` into its closure.
    let launcher = LauncherPending::default();
    *active_launcher_pending()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(launcher.clone());
    let launcher_handle = handle.clone();
    {
        // Ensure the panel always carries the real launcher version (never "—").
        let mut data = app.get_launcher_update_data();
        if data.current_version.is_empty() || data.current_version == "—" {
            data.current_version = launcher_version().into();
            app.set_launcher_update_data(data);
        }
    }
    let spawn_sync = {
        let state = state.clone();
        let handle = handle.clone();
        let busy = busy.clone();
        let cancel_requested = cancel_requested.clone();
        let auto_launch = auto_launch.clone();
        move |app: &AppWindow| {
            if state.game.is_busy() || busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let guard = ClearBusy::new(app, busy.clone());
            cancel_requested.store(false, Ordering::SeqCst);
            forget_stopped_download();
            reset_for_run(app);
            let weak = app.as_weak();
            let state = state.clone();
            let cancel_requested = cancel_requested.clone();
            let auto_launch = auto_launch.clone();
            handle.spawn(async move {
                let started = weak.clone();
                let outcome = run_retry(&state, &cancel_requested, |version| {
                    let version = version.clone();
                    let _ = started.upgrade_in_event_loop(move |app| {
                        mark_download_started(&app, &version);
                    });
                })
                .await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    apply_retry_outcome(&app, outcome);
                    let play_triggered = auto_launch.swap(false, Ordering::SeqCst);
                    let data = app.get_update_data();
                    let should_launch = launch::should_auto_launch_after_sync(
                        &data.phase,
                        play_triggered,
                        data.launching,
                        state.game.is_busy(),
                    );
                    // Hold `busy` and `active_run` until the UI thread finishes applying
                    // the outcome so no concurrent Retry/open_updates can interleave.
                    app.set_update_busy(false);
                    drop(guard);
                    if should_launch {
                        app.invoke_update_launch();
                    }
                });
            });
        }
    };
    {
        let weak = app.as_weak();
        let auto_launch = auto_launch.clone();
        let spawn_sync = spawn_sync.clone();
        app.on_update_retry(move || {
            let Some(app) = weak.upgrade() else { return };
            visited_flag().store(true, Ordering::SeqCst);
            auto_launch.store(false, Ordering::SeqCst);
            spawn_sync(&app);
        });
    }
    {
        let weak = app.as_weak();
        let spawn_sync = spawn_sync.clone();
        app.on_update_shown(move || {
            let Some(app) = weak.upgrade() else { return };
            if !visited_flag().swap(true, Ordering::SeqCst) {
                spawn_sync(&app);
            }
        });
    }
    {
        let weak = app.as_weak();
        let auto_launch = auto_launch.clone();
        let spawn_sync = spawn_sync.clone();
        app.on_open_updates(move |wants_auto_launch| {
            let Some(app) = weak.upgrade() else { return };
            if app.get_main_data().profile_blocked {
                return;
            }
            visited_flag().store(true, Ordering::SeqCst);
            auto_launch.store(wants_auto_launch, Ordering::SeqCst);
            app.invoke_navigate(1);
            spawn_sync(&app);
        });
    }
    {
        let weak = app.as_weak();
        let state = state.clone();
        let handle = handle.clone();
        let busy = busy.clone();
        app.on_update_cancel(move || {
            let Some(app) = weak.upgrade() else { return };
            if !busy.load(Ordering::SeqCst) {
                return;
            }
            let mut data = app.get_update_data();
            if !try_begin_cancel(&mut data) {
                return;
            }
            cancel_requested.store(true, Ordering::SeqCst);
            app.set_update_data(data);
            let state = state.clone();
            handle.spawn(async move {
                if let Err(error) = install::cancel_download(&state).await {
                    eprintln!("cancel_download: {error}");
                }
            });
        });
    }
    {
        let weak = app.as_weak();
        let state = state.clone();
        let busy = busy.clone();
        app.on_update_launch(move || {
            let Some(app) = weak.upgrade() else { return };
            if !launchable(&app.get_update_data())
                || state.game.is_busy()
                || busy.load(Ordering::SeqCst)
                || crate::unsaved::defer_update_launch(&app)
            {
                return;
            }
            if busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let guard = ClearBusy::new(&app, busy.clone());
            let mut data = app.get_update_data();
            data.launching = true;
            clear_launch_error(&mut data);
            data.phase = "launching".into();
            data.status_message = tr!("ЗАПУСК", "ЗАПУСК", "LAUNCHING").into();
            data.step3 = 1;
            app.set_update_data(data);
            let weak = weak.clone();
            let state = state.clone();
            let hide = weak.clone();
            let restore = weak.clone();
            handle.spawn(async move {
                let pending = crate::main_ops::shared_pending();
                let result = launch::launch_game(
                    &state,
                    &pending,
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
                .await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let mut data = app.get_update_data();
                    data.launching = false;
                    let mut resync = false;
                    let ts = stamp();
                    let restore_hidden = result.is_err();
                    match result {
                        Ok(()) => {
                            data.phase = "complete".into();
                            data.status_message = "".into();
                            data.step3 = 2;
                            append_log(
                                &mut data,
                                &ts,
                                tr!("Игра запущена.", "Гру запущено.", "Game process started."),
                                0,
                            );
                        }
                        Err(error) if crate::main_ops::is_pack_recovery_error(&error) => {
                            append_log(
                                &mut data,
                                &ts,
                                tr!(
                                    "Файлы пака изменились — повторяю обновление.",
                                    "Файли пака змінилися — повторюю оновлення.",
                                    "Pack files changed — re-syncing."
                                ),
                                1,
                            );
                            resync = true;
                        }
                        Err(error) => {
                            let line = tr!(
                                format!("ОШИБКА: запуск не удался — {error}"),
                                format!("ПОМИЛКА: запуск не вдався — {error}"),
                                format!("ERROR: Launch failed — {error}")
                            );
                            data.phase = "error".into();
                            data.launch_failed = true;
                            data.status_message = "".into();
                            crate::bridge::clear_room_message(&app);
                            set_update_error(&mut data, error, ErrorContext::Launch);
                            append_log(&mut data, &ts, &line, 3);
                        }
                    }
                    app.set_update_data(data);
                    if restore_hidden && !app.window().is_visible() {
                        crate::single_instance::focus_window(&app);
                    }
                    app.set_update_busy(false);
                    drop(guard);
                    if resync {
                        app.invoke_update_retry();
                    }
                });
            });
        });
    }
    {
        let weak = app.as_weak();
        let state = state.clone();
        let handle = launcher_handle.clone();
        let pending = launcher.clone();
        app.on_launcher_check(move || {
            on_launcher_check(&weak, &state, &handle, &pending);
        });
    }
    {
        let weak = app.as_weak();
        let state = state.clone();
        let handle = launcher_handle.clone();
        let pending = launcher.clone();
        app.on_launcher_install(move || {
            on_launcher_install(&weak, &state, &handle, &pending);
        });
    }
    {
        let weak = app.as_weak();
        let state = state.clone();
        let pending = launcher.clone();
        app.on_launcher_restart(move || {
            on_launcher_restart(&weak, &state, &pending);
        });
    }
    // Tauri App.tsx parity: check for launcher updates automatically on startup
    // in release builds (debug builds intentionally refuse self-update checks).
    if !cfg!(debug_assertions) {
        on_launcher_check(&app.as_weak(), &state, &launcher_handle, &launcher);
    }
}

/// One in-flight launcher self-update at a time (mirrors the TS `pending`
/// guard shared by check/install/restart) plus the staged release the check
/// found, cleared once it is installed or superseded.
#[derive(Clone, Default)]
struct LauncherPending {
    busy: Arc<AtomicBool>,
    release: Arc<std::sync::Mutex<Option<self_update::Release>>>,
    /// `current_exe()` captured before the atomic replace: after Linux swaps
    /// the binary, `current_exe()` resolves to the deleted inode, so restart
    /// must use this path.
    installed_exe: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
}

fn active_launcher_pending() -> &'static Mutex<Option<LauncherPending>> {
    static PENDING: OnceLock<Mutex<Option<LauncherPending>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(None))
}

fn launcher_update_busy_or_installed(data: &LauncherUpdateData) -> bool {
    data.installed
        || matches!(
            data.phase.as_str(),
            "checking" | "downloading" | "verifying" | "installing" | "restarting"
        )
}

/// Silent background launcher self-update check (used after game exit).
/// Skips debug/dev builds, already-installed updates, and in-flight runs;
/// ignores transient network errors so a healthy state stays intact.
pub(crate) fn trigger_silent_launcher_check(app: &AppWindow, handle: &Handle) {
    if cfg!(debug_assertions) || launcher_core::dev::is_dev_build() {
        return;
    }
    let Some(pending) = active_launcher_pending()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    else {
        return;
    };
    let data = app.get_launcher_update_data();
    if launcher_update_busy_or_installed(&data) {
        return;
    }
    if pending.busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = app.as_weak();
    handle.spawn(async move {
        let outcome = self_update::check_for_update().await;
        let release_pending = pending.clone();
        if weak
            .upgrade_in_event_loop(move |app| {
                apply_launcher_check_outcome(&app, &pending, outcome, true);
                pending.busy.store(false, Ordering::SeqCst);
            })
            .is_err()
        {
            release_pending.busy.store(false, Ordering::SeqCst);
        }
    });
}

fn apply_launcher_check_outcome(
    app: &AppWindow,
    pending: &LauncherPending,
    outcome: Result<Option<self_update::Release>, String>,
    silent: bool,
) {
    let mut data = app.get_launcher_update_data();
    if silent && launcher_update_busy_or_installed(&data) {
        return;
    }
    match outcome {
        Ok(Some(release)) => {
            data.phase = "available".into();
            data.update_version = release.version.clone().into();
            data.update_body = release.body.clone().into();
            data.error = "".into();
            data.error_raw = "".into();
            data.checked_at = checked_at_stamp().into();
            *pending.release.lock().unwrap_or_else(|e| e.into_inner()) = Some(release);
        }
        Ok(None) => {
            data.phase = "current".into();
            data.update_version = "".into();
            data.update_body = "".into();
            data.error = "".into();
            data.error_raw = "".into();
            data.checked_at = checked_at_stamp().into();
            *pending.release.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        Err(_) if silent => return,
        Err(error) => {
            data.phase = "error".into();
            set_panel_error(&mut data, error);
        }
    }
    set_launcher_data(app, data);
}

/// Tauri `checkLauncherUpdate`: checking → available/current/error. DEV builds
/// report the current version with no check; debug builds refuse like the
/// Tauri `check_launcher_update` command.
fn on_launcher_check(
    weak: &slint::Weak<AppWindow>,
    state: &Arc<LauncherAppState>,
    handle: &Handle,
    pending: &LauncherPending,
) {
    let _ = state;
    let Some(app) = weak.upgrade() else { return };
    if launcher_core::dev::is_dev_build() {
        let mut data = app.get_launcher_update_data();
        data.phase = "current".into();
        data.current_version = launcher_version().into();
        set_launcher_data(&app, data);
        return;
    }
    if cfg!(debug_assertions) {
        let mut data = app.get_launcher_update_data();
        data.phase = "error".into();
        data.error = tr!(
            "Обновления работают в установленной release-версии лаунчера.",
            "Оновлення працюють у встановленій release-версії лаунчера.",
            "Updates work in an installed release build of the launcher."
        )
        .into();
        data.error_raw = "".into();
        set_launcher_data(&app, data);
        return;
    }
    if pending.busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut data = app.get_launcher_update_data();
    data.phase = "checking".into();
    data.error = "".into();
    data.error_raw = "".into();
    data.current_version = launcher_version().into();
    set_launcher_data(&app, data);
    let weak = weak.clone();
    let pending = pending.clone();
    handle.spawn(async move {
        let outcome = self_update::check_for_update().await;
        let release_pending = pending.clone();
        if weak
            .upgrade_in_event_loop(move |app| {
                apply_launcher_check_outcome(&app, &pending, outcome, false);
                pending.busy.store(false, Ordering::SeqCst);
            })
            .is_err()
        {
            release_pending.busy.store(false, Ordering::SeqCst);
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LauncherBusy {
    Game,
    Operation,
}

impl LauncherBusy {
    fn install_message(self) -> String {
        match self {
            Self::Game => tr!(
                "Закрой игру перед обновлением лаунчера.",
                "Закрий гру перед оновленням лаунчера.",
                "Close the game before updating the launcher."
            )
            .to_string(),
            Self::Operation => Self::operation_message(),
        }
    }

    fn restart_message(self) -> String {
        match self {
            Self::Game => tr!(
                "Закрой игру перед перезапуском лаунчера.",
                "Закрий гру перед перезапуском лаунчера.",
                "Close the game before restarting the launcher."
            )
            .to_string(),
            Self::Operation => Self::operation_message(),
        }
    }

    fn operation_message() -> String {
        tr!(
            "Дождись завершения текущей операции.",
            "Дочекайся завершення поточної операції.",
            "Wait for the current operation to finish."
        )
        .to_string()
    }
}

/// Longest wait for a short operation, such as a settings save, that would
/// otherwise throw away a finished launcher download.
const LAUNCHER_CLAIM_WAIT: Duration = Duration::from_secs(5);

/// Reserves the launcher for replacing or restarting it: no game, pack sync or
/// file operation runs, and none can start while the guard is held.
fn claim_idle_launcher(
    state: &LauncherAppState,
) -> Result<tokio::sync::MutexGuard<'_, ()>, LauncherBusy> {
    let operation = state.operation.try_lock();
    if state.game.is_busy() {
        return Err(LauncherBusy::Game);
    }
    if active_run().load(Ordering::Acquire) {
        return Err(LauncherBusy::Operation);
    }
    operation.map_err(|_| LauncherBusy::Operation)
}

async fn claim_launcher_after_download(
    state: &LauncherAppState,
) -> Result<tokio::sync::MutexGuard<'_, ()>, LauncherBusy> {
    let deadline = Instant::now() + LAUNCHER_CLAIM_WAIT;
    loop {
        match claim_idle_launcher(state) {
            Err(LauncherBusy::Operation) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            claim => return claim,
        }
    }
}

fn refuse_launcher_update(app: &AppWindow, message: String) {
    let mut data = app.get_launcher_update_data();
    data.phase = "error".into();
    data.error = message.into();
    data.error_raw = "".into();
    set_launcher_data(app, data);
}

/// Tauri `installLauncherUpdate`: the staged release downloads with progress,
/// verifies its signature, installs, then the panel offers a restart. Needs a
/// staged check result and an idle game, like the Tauri command.
fn on_launcher_install(
    weak: &slint::Weak<AppWindow>,
    state: &Arc<LauncherAppState>,
    handle: &Handle,
    pending: &LauncherPending,
) {
    let Some(app) = weak.upgrade() else { return };
    if launcher_core::dev::is_dev_build() {
        let mut data = app.get_launcher_update_data();
        data.phase = "error".into();
        data.error = tr!(
            "В DEV-версии лаунчера автообновления нет.",
            "У DEV-версії лаунчера автооновлення немає.",
            "The DEV launcher build has no automatic updates."
        )
        .into();
        data.error_raw = "".into();
        set_launcher_data(&app, data);
        return;
    }
    let release = pending.release.lock().unwrap().clone();
    let Some(release) = release else { return };
    {
        let data = app.get_launcher_update_data();
        if data.installed || data.phase == "restarting" {
            return;
        }
    }
    if let Err(refusal) = claim_idle_launcher(state) {
        refuse_launcher_update(&app, refusal.install_message());
        return;
    }
    if pending.busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut data = app.get_launcher_update_data();
    data.phase = "downloading".into();
    data.error = "".into();
    data.error_raw = "".into();
    data.downloaded = "".into();
    data.total = "".into();
    data.has_total = false;
    data.percent = 0;
    set_launcher_data(&app, data);
    let weak = weak.clone();
    let pending = pending.clone();
    let state = state.clone();
    // Capture before the atomic replace: after Linux swaps the binary,
    // `current_exe()` points at the deleted inode (and inside an AppImage
    // we must replace/relaunch `$APPIMAGE`, not the ephemeral FUSE mount).
    let exe_before = self_update::current_install_target().ok();
    handle.spawn(async move {
        let progress = weak.clone();
        let stage_weak = weak.clone();
        let mut last_emit = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);
        let mut refusal = None;
        let outcome = self_update::install_release(
            &release,
            async {
                claim_launcher_after_download(&state).await.map_err(|busy| {
                    let message = busy.install_message();
                    refusal = Some(message.clone());
                    message
                })
            },
            move |downloaded: u64, total: Option<u64>| {
                let now = std::time::Instant::now();
                let finished = total.is_some_and(|total| total != 0 && downloaded >= total);
                if !finished
                    && now.duration_since(last_emit) < std::time::Duration::from_millis(100)
                {
                    return;
                }
                last_emit = now;
                let _ = progress.upgrade_in_event_loop(move |app| {
                    let mut data = app.get_launcher_update_data();
                    data.phase = "downloading".into();
                    data.downloaded = units::size(downloaded).into();
                    match total {
                        Some(total) => {
                            data.total = units::size(total).into();
                            data.has_total = true;
                            data.percent = downloaded
                                .min(total)
                                .saturating_mul(100)
                                .checked_div(total)
                                .unwrap_or(0) as i32;
                        }
                        None => {
                            data.total = "".into();
                            data.has_total = false;
                            data.percent = 0;
                        }
                    }
                    set_launcher_data(&app, data);
                });
            },
            move |stage: self_update::InstallStage| {
                let phase = match stage {
                    self_update::InstallStage::Verifying => "verifying",
                    self_update::InstallStage::Installing => "installing",
                };
                let _ = stage_weak.upgrade_in_event_loop(move |app| {
                    let mut data = app.get_launcher_update_data();
                    set_panel_phase(&mut data, phase);
                    set_launcher_data(&app, data);
                });
            },
        )
        .await;
        let _ = weak.upgrade_in_event_loop(move |app| {
            pending.busy.store(false, Ordering::SeqCst);
            if let Some(message) = refusal {
                refuse_launcher_update(&app, message);
                return;
            }
            let mut data = app.get_launcher_update_data();
            match outcome {
                Ok(()) => {
                    set_panel_phase(&mut data, "installed");
                    data.installed = true;
                    *pending.release.lock().unwrap() = None;
                    *pending.installed_exe.lock().unwrap() = exe_before;
                }
                Err(error) => {
                    data.phase = "error".into();
                    set_panel_error(&mut data, error);
                }
            }
            set_launcher_data(&app, data);
        });
    });
}

/// Tauri `restartLauncher`: an installed update restarts the process once the
/// game is idle; anything else is a no-op.
fn on_launcher_restart(
    weak: &slint::Weak<AppWindow>,
    state: &Arc<LauncherAppState>,
    pending: &LauncherPending,
) {
    let Some(app) = weak.upgrade() else { return };
    {
        let data = app.get_launcher_update_data();
        if !data.installed || data.phase == "restarting" {
            return;
        }
    }
    let _operation = match claim_idle_launcher(state) {
        Ok(operation) => operation,
        Err(refusal) => {
            refuse_launcher_update(&app, refusal.restart_message());
            return;
        }
    };
    if crate::unsaved::defer_launcher_restart(&app) {
        return;
    }
    let mut data = app.get_launcher_update_data();
    data.phase = "restarting".into();
    data.error = "".into();
    data.error_raw = "".into();
    set_launcher_data(&app, data);
    // Restart the pre-replace path captured at install time: after the
    // atomic replace `current_exe()` is the deleted inode.
    let restart = match pending.installed_exe.lock().unwrap().clone() {
        Some(executable) => self_update::restart_launcher_with(&executable),
        None => self_update::restart_launcher(),
    };
    match restart {
        Ok(()) => std::process::exit(0),
        Err(error) => {
            let mut data = app.get_launcher_update_data();
            data.phase = "error".into();
            set_panel_error(&mut data, error);
            set_launcher_data(&app, data);
        }
    }
}

fn reset_for_run(app: &AppWindow) {
    reset_weighted_progress();
    reset_mirror_state();
    let mut data = app.get_update_data();
    data.phase = "checking".into();
    data.status_message = "".into();
    data.can_cancel = false;
    data.progress = 0.0;
    data.progress_unit = "bytes".into();
    data.current_file = "".into();
    data.file_index = 0;
    data.file_count = 0;
    data.downloaded = "—".into();
    data.total = "".into();
    data.remaining = "—".into();
    data.speed = "—".into();
    data.mirror_name = "—".into();
    data.mirror_status = "".into();
    data.mirror_speed = "".into();
    data.mirror_bad = false;
    data.error = "".into();
    data.error_raw = "".into();
    data.launching = false;
    data.launch_failed = false;
    data.step0 = 1;
    data.step1 = 0;
    data.step2 = 0;
    data.step3 = 0;
    let ts = stamp();
    data.log = log(&[(
        ts.as_str(),
        tr!(
            "Подключение к серверу обновлений…",
            "Підключення до сервера оновлень…",
            "Connecting to the update server…"
        ),
        1,
    )]);
    app.set_update_data(data);
}

/// One pack-sync run: check the manifest, download when outdated (Tauri
/// `UpdateScreen` run: setup → java/loader/prune → download → verify).
/// `on_download_start` arms the UI (downloading phase, cancel) the moment the
/// install starts, mirroring the Tauri screen — the check phase alone leaves
/// cancel unreachable.
async fn run_retry(
    state: &LauncherAppState,
    cancel_requested: &AtomicBool,
    on_download_start: impl FnOnce(&VersionCheckResult),
) -> RetryOutcome {
    let version = match pack_check::check_modpack_version(state, |dir, meta| {
        let loader = meta
            .loader
            .as_ref()
            .map(|loader| minecraft::loader_version_id(&meta.minecraft, loader));
        loader
            .as_ref()
            .is_none_or(|loader| minecraft::loader_profile_exists(dir, loader))
            && minecraft::has_launch_dependencies(dir, &meta.minecraft, loader.as_deref())
    })
    .await
    {
        Ok(version) => version,
        Err(error) => return RetryOutcome::CheckFailed(error),
    };
    if !version.needs_update && version.java_ok && version.loader_ok {
        return RetryOutcome::UpToDate(version);
    }
    on_download_start(&version);
    match install::download_modpack(state).await {
        Ok(()) => RetryOutcome::Complete(version),
        Err(_) if cancel_requested.load(Ordering::SeqCst) => {
            RetryOutcome::Cancelled(version.remote_version)
        }
        Err(error) => RetryOutcome::DownloadFailed {
            remote_version: version.remote_version,
            error,
        },
    }
}

enum RetryOutcome {
    UpToDate(VersionCheckResult),
    Complete(VersionCheckResult),
    Cancelled(String),
    CheckFailed(String),
    DownloadFailed {
        remote_version: String,
        error: String,
    },
}

/// Tauri `UpdateScreen` run: once the check says an update is needed, the
/// screen enters `downloading` before the backend install tasks run — that
/// transition is what arms cancel.
fn mark_download_started(app: &AppWindow, version: &VersionCheckResult) {
    let host = host_of(&version.mirror).to_owned();
    {
        let mut state = mirror_state().lock().unwrap_or_else(|e| e.into_inner());
        state.manifest_mirror = host.clone();
        state.installer_mirror = None;
    }
    let mut data = app.get_update_data();
    data.phase = "downloading".into();
    data.can_cancel = true;
    if !version.remote_version.is_empty() {
        data.patch = tr!(
            format!("ПАТЧ {}", version.remote_version),
            format!("ПАТЧ {}", version.remote_version),
            format!("PATCH {}", version.remote_version)
        )
        .into();
    }
    data.mirror_name = host.into();
    data.mirror_status = tr!("ОНЛАЙН", "ОНЛАЙН", "ONLINE").into();
    data.mirror_speed = "".into();
    data.mirror_bad = false;
    data.file_count = version.file_count.min(i32::MAX as usize) as i32;
    data.current_file = tr!(
        "Подготовка установки",
        "Підготовка встановлення",
        "Preparing the install"
    )
    .into();
    data.downloaded = "—".into();
    data.total = "".into();
    data.remaining = "—".into();
    data.speed = "—".into();
    data.step0 = 2;
    data.step1 = 1;
    let ts = stamp();
    let fetched = versions_line(version);
    append_log(&mut data, &ts, &fetched, 0);
    if !version.loader_ok {
        append_log(
            &mut data,
            &ts,
            tr!(
                "Нужен Fabric — установлю.",
                "Потрібен Fabric — встановлю.",
                "Fabric is required — installing."
            ),
            1,
        );
    }
    if let Some(java) = version.java.as_ref().filter(|_| !version.java_ok) {
        let java_line = tr!(
            format!("Нужна Java {} — установлю.", java.version),
            format!("Потрібна Java {} — встановлю.", java.version),
            format!("Java {} is required — installing.", java.version)
        );
        append_log(&mut data, &ts, &java_line, 1);
    }
    let (from, to) = (&version.installed_version, &version.remote_version);
    let started = tr!(
        format!("Обновление: {from} → {to}"),
        format!("Оновлення: {from} → {to}"),
        format!("Updating: {from} → {to}")
    );
    append_log(&mut data, &ts, &started, 1);
    append_log(
        &mut data,
        &ts,
        tr!(
            "Подготовка к установке…",
            "Підготовка до встановлення…",
            "Preparing the install…"
        ),
        1,
    );
    app.set_update_data(data);
}

fn versions_line(version: &VersionCheckResult) -> String {
    let (latest, installed) = (&version.remote_version, &version.installed_version);
    tr!(
        format!("Последняя версия {latest}, установлена {installed}."),
        format!("Остання версія {latest}, встановлено {installed}."),
        format!("Latest version {latest}, installed {installed}.")
    )
}

/// Cancel reaches the installer only from a cancelable download; anything
/// else leaves `cancel_requested` clear so a later failure is not mislabeled
/// as a cancel.
fn try_begin_cancel(data: &mut crate::UpdateData) -> bool {
    if data.phase != "downloading" || !data.can_cancel {
        return false;
    }
    data.can_cancel = false;
    data.status_message = tr!(
        "Отмена загрузки…",
        "Скасування завантаження…",
        "Cancelling the download…"
    )
    .into();
    true
}

/// Clears `busy` and `active_run` when a spawned run ends on the UI thread,
/// even on panic or a dead window — without it one wedged task blocks every
/// later retry/launch/cancel.
struct ClearBusy {
    busy: Arc<AtomicBool>,
    weak: slint::Weak<AppWindow>,
    _active: ActiveRunGuard,
}

impl ClearBusy {
    fn new(app: &AppWindow, busy: Arc<AtomicBool>) -> Self {
        app.set_update_busy(true);
        Self {
            busy,
            weak: app.as_weak(),
            _active: enter_active_run(),
        }
    }
}

impl Drop for ClearBusy {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::SeqCst);
        let busy = self.busy.clone();
        let _ = self.weak.upgrade_in_event_loop(move |app| {
            app.set_update_busy(busy.load(Ordering::SeqCst));
        });
    }
}

/// Apply a finished pack-sync run on the UI thread (Tauri phase/step/log flow).
fn apply_retry_outcome(app: &AppWindow, outcome: RetryOutcome) {
    let mut data = app.get_update_data();
    data.can_cancel = false;
    data.speed = "—".into();
    data.mirror_speed = "".into();
    {
        mirror_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .installer_mirror = None;
    }
    let ts = stamp();
    let mut synced_version: Option<VersionCheckResult> = None;
    match outcome {
        RetryOutcome::UpToDate(version) => {
            let host = host_of(&version.mirror).to_owned();
            mirror_state()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .manifest_mirror = host.clone();
            visited_flag().store(true, Ordering::SeqCst);
            if !version.remote_version.is_empty() {
                *synced_remote_version()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(version.remote_version.clone());
            }
            data.phase = "uptodate".into();
            data.status_message = "".into();
            data.progress_unit = "bytes".into();
            data.progress = 100.0;
            if !version.remote_version.is_empty() {
                data.patch = tr!(
                    format!("ПАТЧ {}", version.remote_version),
                    format!("ПАТЧ {}", version.remote_version),
                    format!("PATCH {}", version.remote_version)
                )
                .into();
            }
            data.mirror_name = host.into();
            data.mirror_status = tr!("ОНЛАЙН", "ОНЛАЙН", "ONLINE").into();
            data.mirror_bad = false;
            data.file_count = version.file_count.min(i32::MAX as usize) as i32;
            data.downloaded = units::size(version.total_size).into();
            data.total = units::size(version.total_size).into();
            data.remaining = "—".into();
            data.step0 = 2;
            data.step1 = 2;
            data.step2 = 2;
            let fetched = versions_line(&version);
            append_log(&mut data, &ts, &fetched, 0);
            append_log(
                &mut data,
                &ts,
                tr!(
                    "Пак актуален, загрузка не нужна.",
                    "Пак актуальний, завантаження не потрібне.",
                    "The pack is up to date, nothing to download."
                ),
                0,
            );
            synced_version = Some(version);
        }
        RetryOutcome::Complete(mut version) => {
            let host = host_of(&version.mirror).to_owned();
            mirror_state()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .manifest_mirror = host.clone();
            visited_flag().store(true, Ordering::SeqCst);
            if !version.remote_version.is_empty() {
                *synced_remote_version()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(version.remote_version.clone());
            }
            let installed = &version.remote_version;
            let done = tr!(
                format!("Пак {installed} установлен."),
                format!("Пак {installed} встановлено."),
                format!("Pack {installed} installed.")
            );
            data.phase = "complete".into();
            data.status_message = "".into();
            data.progress_unit = "bytes".into();
            data.progress = 100.0;
            if !version.remote_version.is_empty() {
                data.patch = tr!(
                    format!("ПАТЧ {}", version.remote_version),
                    format!("ПАТЧ {}", version.remote_version),
                    format!("PATCH {}", version.remote_version)
                )
                .into();
            }
            data.mirror_name = host.into();
            data.mirror_status = tr!("ОНЛАЙН", "ОНЛАЙН", "ONLINE").into();
            data.mirror_bad = false;
            let (run_downloaded, run_total) = {
                let mut tracker = lock_weighted_progress();
                let pair = (tracker.transfer.downloaded, tracker.transfer.total);
                tracker.reset();
                pair
            };
            let final_bytes = run_total.max(run_downloaded);
            if final_bytes > 0 {
                let formatted = units::size(final_bytes);
                data.downloaded = formatted.clone().into();
                data.total = formatted.into();
            } else if version.total_size > 0
                && (data.total.is_empty() || data.total == units::size(0) || data.downloaded == "—")
            {
                let formatted = units::size(version.total_size);
                data.downloaded = formatted.clone().into();
                data.total = formatted.into();
            }
            data.remaining = "—".into();
            data.step0 = 2;
            data.step1 = 2;
            data.step2 = 2;
            append_log(
                &mut data,
                &ts,
                tr!(
                    "Файлы скачаны и проверены.",
                    "Файли завантажено й перевірено.",
                    "Files downloaded and verified."
                ),
                0,
            );
            append_log(&mut data, &ts, &done, 0);
            version.installed_version = version.remote_version.clone();
            version.needs_update = false;
            version.java_ok = true;
            version.loader_ok = true;
            synced_version = Some(version);
        }
        RetryOutcome::Cancelled(remote_version) => {
            remember_stopped_download(remote_version);
            data.phase = "cancelled".into();
            data.status_message = "".into();
            data.error = cancelled_message().into();
            data.error_raw = "".into();
            data.step0 = 2;
            data.step1 = 1;
            append_log(
                &mut data,
                &ts,
                tr!(
                    "Загрузка отменена.",
                    "Завантаження скасовано.",
                    "Download cancelled."
                ),
                2,
            );
        }
        RetryOutcome::CheckFailed(error) => {
            let line = tr!(
                format!("ОШИБКА: не удалось узнать версию пака — {error}"),
                format!("ПОМИЛКА: не вдалося дізнатися версію пака — {error}"),
                format!("ERROR: Couldn't get the pack version — {error}")
            );
            data.phase = "error".into();
            data.mirror_status = tr!("ОФЛАЙН", "ОФЛАЙН", "OFFLINE").into();
            data.mirror_bad = true;
            set_update_error(&mut data, error, ErrorContext::ModpackCheck);
            data.step0 = 1;
            append_log(&mut data, &ts, &line, 3);
        }
        RetryOutcome::DownloadFailed {
            remote_version,
            error,
        } => {
            remember_stopped_download(remote_version);
            let line = tr!(
                format!("ОШИБКА: загрузка не удалась — {error}"),
                format!("ПОМИЛКА: завантаження не вдалося — {error}"),
                format!("ERROR: Download failed — {error}")
            );
            data.phase = "error".into();
            set_update_error(&mut data, error, ErrorContext::ModpackDownload);
            data.step0 = 2;
            data.step1 = 1;
            append_log(&mut data, &ts, &line, 3);
        }
    }
    app.set_update_data(data);
    if let Some(version) = synced_version {
        let mut main = app.get_main_data();
        main.checking = false;
        main.check_error = "".into();
        main.launch_error = "".into();
        main.launch_stale = false;
        crate::main_ops::apply_version(&mut main, version);
        app.set_main_data(main);
    }
}

/// Tauri `formatMirror`: the update screen shows the mirror host, not the URL.
fn host_of(url: &str) -> &str {
    let url = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    url.split('/').next().unwrap_or(url)
}

fn stamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// Tauri `new Date(checkedAt).toLocaleString('ru-RU')` (`dd.mm.yyyy, hh:mm:ss`).
fn checked_at_stamp() -> String {
    chrono::Local::now()
        .format("%d.%m.%Y, %H:%M:%S")
        .to_string()
}

fn launcher_version() -> &'static str {
    // Own crate version on the native release line: the self-update channel
    // is the native manifest, never the Tauri one, so the crate carries the
    // release-line version the cutover ships.
    env!("CARGO_PKG_VERSION")
}

/// Signed self-update for the native launcher: same release channel, pinned
/// key and verification rules as the Tauri updater
/// (`src-tauri/src/updater.rs` + `src-tauri/src/native_update.rs`).
/// Keep the three in sync on rotation.
///
/// Check fetches latest-native.json and stages the platform release. Install streams
/// the artifact with progress, verifies the minisign signature (tamper
/// reject, including the signed-version pin when the signature carries one),
/// then installs. Linux replaces the binary atomically with a `.previous`
/// backup (`rollback` restores it). Windows hands the verified bytes to the
/// OS installer, which owns rollback there.
pub mod self_update {
    use launcher_core::tr;
    use std::collections::HashMap;
    use std::path::Path;

    /// Pinned minisign public key matching the release signing keypair.
    pub const UPDATE_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDk0RTBFNTI0NUE1MjBGQTYKUldTbUQxSmFKT1hnbEY3SllsMkF0dm1BNTdBK1Bnc29KWVdVK2x6SG93RmJhWUUyaGYzaUpISmMK";
    /// Canonical release updater manifest on the latest GitHub release.
    pub const UPDATE_ENDPOINT: &str =
        "https://github.com/Blockfield/Blockfield-Launcher/releases/latest/download/latest.json";

    const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
    const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
    #[cfg(target_os = "linux")]
    const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;
    #[cfg(target_os = "linux")]
    const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
    #[cfg(target_os = "linux")]
    const MARKER: &str = ".blockfield-native-install";

    /// Install stage reported back to the panel between download and done.
    pub enum InstallStage {
        Verifying,
        Installing,
    }

    /// A staged platform release: version the manifest announced, its notes,
    /// and where to fetch the signed bytes.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Release {
        pub version: String,
        pub body: String,
        pub url: String,
        pub signature: String,
    }

    #[derive(serde::Deserialize)]
    struct Manifest {
        version: String,
        #[serde(default)]
        notes: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        platforms: HashMap<String, ManifestPlatform>,
    }

    #[derive(serde::Deserialize)]
    struct ManifestPlatform {
        url: String,
        signature: String,
    }

    fn http_client() -> Result<reqwest::Client, String> {
        // Manifest check keeps a 15s total ceiling; package bytes use the
        // dedicated package client below (connect + idle-read only, no total
        // cap so slow links can still finish 20-50MB artifacts).
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| e.to_string())
    }

    fn package_client() -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())
    }

    /// Windows manifest target order: an NSIS install places `uninstall.exe`
    /// beside the launcher, so prefer `-nsis` to stay on NSIS instead of
    /// installing MSI side-by-side; MSI installs prefer the default MSI key.
    pub fn windows_platform_targets(executable: &Path) -> Vec<String> {
        let arch = std::env::consts::ARCH;
        let is_nsis = executable
            .parent()
            .is_some_and(|dir| dir.join("uninstall.exe").is_file());
        if is_nsis {
            vec![format!("windows-{arch}-nsis"), format!("windows-{arch}")]
        } else {
            vec![format!("windows-{arch}"), format!("windows-{arch}-nsis")]
        }
    }

    /// Path to replace and relaunch on self-update: on Linux inside an
    /// AppImage, `$APPIMAGE` is the real file on disk while `current_exe()`
    /// points into the ephemeral `/tmp/.mount_*` mount.
    pub fn current_install_target() -> Result<std::path::PathBuf, String> {
        let current = std::env::current_exe().map_err(|e| e.to_string())?;
        #[cfg(target_os = "linux")]
        {
            if let Some(appimage) = std::env::var_os("APPIMAGE")
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from)
                .filter(|path| path.is_file())
            {
                return Ok(appimage);
            }
        }
        Ok(current)
    }

    /// Manifest platform keys to try in order. On Linux, an AppImage updates
    /// via `linux-{arch}-appimage` / `linux-{arch}` while a marker install
    /// updates via `linux-{arch}-deb`; Windows matches the installed flavor
    /// (NSIS vs MSI).
    pub fn platform_targets(executable: &Path) -> Result<Vec<String>, String> {
        #[cfg(target_os = "linux")]
        {
            let arch = std::env::consts::ARCH;
            if is_appimage_file(executable) {
                return Ok(vec![
                    format!("linux-{arch}-appimage"),
                    format!("linux-{arch}"),
                ]);
            }
            let marker = executable
                .parent()
                .is_some_and(|dir| dir.join(MARKER).is_file());
            if !marker {
                return Err(super::UNSUPPORTED_INSTALL_MSG.into());
            }
            Ok(vec![format!("linux-{arch}-deb")])
        }
        #[cfg(target_os = "windows")]
        {
            Ok(windows_platform_targets(executable))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = executable;
            Err("Self-update is supported on Linux and Windows only".into())
        }
    }

    /// Parse the manifest, pick the first platform entry we ship, and report
    /// the release only when it is newer than the running binary (Tauri
    /// `release.version > current_version`, no downgrades).
    pub fn check_manifest(
        text: &str,
        targets: &[String],
        current: &str,
    ) -> Result<Option<Release>, String> {
        let manifest: Manifest =
            serde_json::from_str(text).map_err(|e| format!("Invalid update manifest: {e}"))?;
        let current = semver::Version::parse(current)
            .map_err(|e| format!("Invalid current version {current:?}: {e}"))?;
        let announced = semver::Version::parse(manifest.version.trim())
            .map_err(|e| format!("Invalid announced version {:?}: {e}", manifest.version))?;
        if announced <= current {
            return Ok(None);
        }
        let platform = targets
            .iter()
            .find_map(|target| manifest.platforms.get(target))
            .ok_or_else(|| format!("No update for this platform (tried {})", targets.join(", ")))?;
        if platform.url.trim().is_empty() || platform.signature.trim().is_empty() {
            return Err("Update entry is missing its URL or signature".into());
        }
        Ok(Some(Release {
            version: announced.to_string(),
            body: manifest
                .notes
                .or(manifest.body)
                .map(|notes| notes.trim().to_string())
                .unwrap_or_default(),
            url: platform.url.trim().to_string(),
            signature: platform.signature.trim().to_string(),
        }))
    }

    /// Full check pipeline: current binary → targets → manifest → staged
    /// release or `None` when up to date. A missing native manifest (404:
    /// no native artifacts published yet) is quietly "no update", not an
    /// error; anything else failing stays an error.
    pub async fn check_for_update() -> Result<Option<Release>, String> {
        let executable = current_install_target()?;
        check_for_update_at(UPDATE_ENDPOINT, &executable, super::launcher_version()).await
    }

    /// Check pipeline against an explicit endpoint, executable path and version
    /// (used by production `check_for_update` and end-to-end self-update tests).
    pub async fn check_for_update_at(
        endpoint: &str,
        executable: &Path,
        current_version: &str,
    ) -> Result<Option<Release>, String> {
        let targets = platform_targets(executable)?;
        let client = http_client()?;
        let Some(text) = fetch_manifest(&client, endpoint).await? else {
            return Ok(None);
        };
        check_manifest(&text, &targets, current_version)
    }

    async fn fetch_manifest(client: &reqwest::Client, url: &str) -> Result<Option<String>, String> {
        let response = client.get(url).send().await.map_err(|e| e.to_string())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response.error_for_status().map_err(|e| e.to_string())?;
        let text = response.text().await.map_err(|e| e.to_string())?;
        if text.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("Update manifest is too large".into());
        }
        Ok(Some(text))
    }

    /// Stream the artifact with `(downloaded, total)` progress, capped like
    /// the Tauri deb path; the signature is verified by the caller before any
    /// byte is trusted.
    async fn download_bytes(
        client: &reqwest::Client,
        url: &str,
        mut on_progress: impl FnMut(u64, Option<u64>),
    ) -> Result<Vec<u8>, String> {
        let mut response = client
            .get(url)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
        let total = response.content_length().filter(|total| *total > 0);
        if total.is_some_and(|total| total > MAX_PACKAGE_BYTES) {
            return Err("Update package is too large".into());
        }
        on_progress(0, total);
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > MAX_PACKAGE_BYTES {
                return Err("Update package is too large".into());
            }
            on_progress(bytes.len() as u64, total);
        }
        on_progress(bytes.len() as u64, total.or(Some(bytes.len() as u64)));
        Ok(bytes)
    }

    /// Minisign verification exactly like the Tauri updater plugin: the
    /// manifest signature is base64 wrapping the minisign text, the key id
    /// must match the pinned key, and when the signature carries a `version:`
    /// trusted-comment field it must equal the announced version — otherwise a
    /// tampered manifest could pair a new version number with an older signed
    /// release.
    pub fn verify_signature(
        data: &[u8],
        signature_base64: &str,
        announced_version: &str,
    ) -> Result<(), String> {
        verify_signature_with_key(data, signature_base64, announced_version, UPDATE_PUBKEY)
    }

    fn verify_signature_with_key(
        data: &[u8],
        signature_base64: &str,
        announced_version: &str,
        pubkey_base64: &str,
    ) -> Result<(), String> {
        use base64::Engine as _;
        let text = base64::engine::general_purpose::STANDARD
            .decode(signature_base64.trim())
            .map_err(|e| format!("Invalid update signature: {e}"))?;
        let text =
            std::str::from_utf8(&text).map_err(|_| "Invalid update signature".to_string())?;
        let signature = minisign_verify::Signature::decode(text)
            .map_err(|e| format!("Invalid update signature: {e}"))?;
        // UPDATE_PUBKEY (and tauri.conf.json `plugins.updater.pubkey`) is
        // outer-base64(minisign public-key text): decode it first, then parse
        // the text form.
        let key_text = base64::engine::general_purpose::STANDARD
            .decode(pubkey_base64.trim())
            .map_err(|e| format!("Invalid pinned update key: {e}"))?;
        let key_text =
            std::str::from_utf8(&key_text).map_err(|_| "Invalid pinned update key".to_string())?;
        let public_key = minisign_verify::PublicKey::decode(key_text)
            .map_err(|e| format!("Invalid pinned update key: {e}"))?;
        public_key
            .verify(data, &signature, true)
            .map_err(|e| format!("Update signature check failed: {e}"))?;
        if let Some(signed) = signature
            .trusted_comment()
            .split('\t')
            .find_map(|field| field.strip_prefix("version:"))
            && signed != announced_version
        {
            return Err("Update was signed for a different version".into());
        }
        Ok(())
    }

    /// Download → verify → install one staged release, reporting the
    /// verify/install transitions so the panel can show them. `claim` is
    /// awaited right before the install; its guard is held until the install ends.
    pub async fn install_release<Guard: Send>(
        release: &Release,
        claim: impl Future<Output = Result<Guard, String>>,
        on_progress: impl FnMut(u64, Option<u64>),
        on_stage: impl FnMut(InstallStage),
    ) -> Result<(), String> {
        let executable = current_install_target()?;
        install_release_with(
            release,
            UPDATE_PUBKEY,
            executable,
            claim,
            on_progress,
            on_stage,
        )
        .await
    }

    /// Same download → verify → install pipeline with an explicit pinned
    /// public key and target executable (production `install_release` plus
    /// end-to-end tests with a throwaway key and temp install).
    pub async fn install_release_with<Guard: Send>(
        release: &Release,
        pubkey_base64: &str,
        executable: std::path::PathBuf,
        claim: impl Future<Output = Result<Guard, String>>,
        on_progress: impl FnMut(u64, Option<u64>),
        mut on_stage: impl FnMut(InstallStage),
    ) -> Result<(), String> {
        let client = package_client()?;
        let bytes = download_bytes(&client, &release.url, on_progress).await?;
        on_stage(InstallStage::Verifying);
        verify_signature_with_key(&bytes, &release.signature, &release.version, pubkey_base64)?;
        let _claimed = claim.await?;
        on_stage(InstallStage::Installing);
        tokio::task::spawn_blocking(move || install_package(&bytes, &executable))
            .await
            .map_err(|e| e.to_string())?
    }

    /// Restart into the freshly installed binary (Tauri `relaunch`).
    /// `captured` is `current_exe()` taken before the atomic replace;
    /// `current` is `current_exe()` now. Prefers the capture; strips the
    /// Linux ` (deleted)` suffix when falling back.
    pub fn resolve_restart_path(captured: Option<&Path>, current: &Path) -> std::path::PathBuf {
        if let Some(captured) = captured {
            return captured.to_path_buf();
        }
        let current = current.to_string_lossy();
        if let Some(stripped) = current.strip_suffix(" (deleted)") {
            return std::path::PathBuf::from(stripped);
        }
        std::path::PathBuf::from(current.as_ref())
    }

    /// Restart the given binary (pre-replace path after an atomic install).
    pub fn restart_launcher_with(executable: &Path) -> Result<(), String> {
        launcher_core::host_env::command(executable)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| {
                tr!(
                    format!("Не удалось перезапустить лаунчер: {e}"),
                    format!("Не вдалося перезапустити лаунчер: {e}"),
                    format!("Couldn't restart the launcher: {e}")
                )
            })?;
        Ok(())
    }

    /// Restart into the freshly installed binary.
    pub fn restart_launcher() -> Result<(), String> {
        let executable = current_install_target()?;
        restart_launcher_with(&resolve_restart_path(None, &executable))
    }

    /// Install verified bytes for this OS. Linux supports both AppImage
    /// in-place replacement and marker `.deb` binary extraction.
    #[cfg(target_os = "linux")]
    pub fn install_package(package: &[u8], executable: &Path) -> Result<(), String> {
        if is_appimage_file(executable) {
            validate_appimage(package)?;
            return replace_executable(package, executable, false)
                .map(|_| ())
                .map_err(|e| e.to_string());
        }
        let binary = extract_binary(package)?;
        replace_binary(&binary, executable)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Install verified bytes for this OS. Windows: stage the MSI/setup next
    /// to no user data and hand it to the OS installer, which owns the
    /// replace and its own rollback (same division as the Tauri updater).
    #[cfg(target_os = "windows")]
    pub fn install_package(package: &[u8], _executable: &Path) -> Result<(), String> {
        let msi = is_windows_msi(package);
        let staged = std::env::temp_dir().join(windows_staged_filename(msi));
        std::fs::write(&staged, package).map_err(|e| e.to_string())?;
        // Tauri updater behaviour: the OS installer owns completion. Launch
        // it and exit this (still-old) process instead of reporting
        // "installed" before the installer result is known.
        windows_installer_command(&staged, msi)
            .spawn()
            .map_err(|e| e.to_string())?;
        std::process::exit(0);
    }

    /// OLE compound magic = MSI; anything else we ship for Windows is the
    /// NSIS setup exe.
    #[cfg(any(target_os = "windows", test))]
    fn is_windows_msi(package: &[u8]) -> bool {
        package.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
    }

    #[cfg(any(target_os = "windows", test))]
    fn windows_staged_filename(msi: bool) -> &'static str {
        if msi {
            "blockfield-launcher-update.msi"
        } else {
            "blockfield-launcher-update.exe"
        }
    }

    #[cfg(any(target_os = "windows", test))]
    fn windows_installer_command(staged: &Path, msi: bool) -> std::process::Command {
        if msi {
            let mut command = std::process::Command::new("msiexec");
            command
                .arg("/i")
                .arg(staged)
                .arg("/passive")
                .arg("/promptrestart")
                .arg("AUTOLAUNCHAPP=True");
            command
        } else {
            let mut command = std::process::Command::new(staged);
            command.args(["/P", "/UPDATE", "/R"]);
            command
        }
    }

    /// Sibling `.previous` backup path for `executable` (keeps dual-channel
    /// `blockfield-native` and `blockfield-launcher` backups separate).
    #[cfg(target_os = "linux")]
    pub fn backup_path(executable: &Path) -> std::io::Result<std::path::PathBuf> {
        let directory = executable
            .parent()
            .ok_or_else(|| std::io::Error::other("No install directory"))?;
        let name = executable
            .file_name()
            .ok_or_else(|| std::io::Error::other("No executable name"))?;
        let mut backup = name.to_os_string();
        backup.push(".previous");
        Ok(directory.join(backup))
    }

    /// Restore the `.previous` backup over the executable (Linux; the backup
    /// is written by every install before the running binary is replaced).
    /// Re-validates the backup format first so rollback never installs a
    /// corrupt binary, but never touches the backup itself. No `ldd` gate
    /// here: the recovery path stays usable when the toolchain moved on —
    /// the backup ran as this binary before.
    #[cfg(target_os = "linux")]
    pub fn rollback(executable: &Path) -> Result<(), String> {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let directory = executable
            .parent()
            .ok_or_else(|| "No install directory".to_string())?;
        let backup = backup_path(executable).map_err(|e| e.to_string())?;
        let previous =
            std::fs::read(&backup).map_err(|e| format!("No rollback backup available: {e}"))?;
        if validate_binary(&previous).is_err() && validate_appimage(&previous).is_err() {
            return Err("Rollback backup is invalid".into());
        }
        let mut staged = tempfile::NamedTempFile::new_in(directory).map_err(|e| e.to_string())?;
        staged.write_all(&previous).map_err(|e| e.to_string())?;
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        staged.as_file().sync_all().map_err(|e| e.to_string())?;
        staged.persist(executable).map_err(|e| e.to_string())?;
        std::fs::File::open(directory)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// No local backup on this OS: the MSI/setup owns replace and rollback.
    #[cfg(not(target_os = "linux"))]
    pub fn rollback(_executable: &Path) -> Result<(), String> {
        Err("Rollback is handled by the OS installer on this platform".into())
    }

    /// Debian payload extraction: `data.tar.gz` must carry exactly one regular
    /// `usr/bin/blockfield-native` (or cutover `usr/bin/blockfield-launcher`)
    /// file holding a native ELF executable for this CPU (AppImages rejected).
    #[cfg(target_os = "linux")]
    fn extract_binary(package: &[u8]) -> Result<Vec<u8>, String> {
        use std::io::{Cursor, Read as _};
        if package.len() as u64 > MAX_PACKAGE_BYTES || !package.starts_with(b"!<arch>\n") {
            return Err("Invalid or oversized Debian update package".into());
        }
        let mut archive = ar::Archive::new(Cursor::new(package));
        let mut seen_data = false;
        let mut binary = None;
        while let Some(entry) = archive.next_entry() {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.header().identifier() != b"data.tar.gz" {
                continue;
            }
            if seen_data {
                return Err("Duplicate update payload".into());
            }
            seen_data = true;
            let decoder = flate2::read::GzDecoder::new(entry).take(MAX_UNPACKED_BYTES);
            let mut data = tar::Archive::new(decoder);
            for entry in data.entries().map_err(|e| e.to_string())? {
                let mut entry = entry.map_err(|e| e.to_string())?;
                let path = entry.path().map_err(|e| e.to_string())?;
                let path = path.strip_prefix(".").unwrap_or(&path);
                if path != Path::new("usr/bin/blockfield-native")
                    && path != Path::new("usr/bin/blockfield-launcher")
                {
                    continue;
                }
                if binary.is_some()
                    || !entry.header().entry_type().is_file()
                    || entry.size() > MAX_BINARY_BYTES
                {
                    return Err("Invalid launcher executable in update".into());
                }
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                validate_binary(&bytes)?;
                binary = Some(bytes);
            }
        }
        binary.ok_or_else(|| {
            "Update does not contain usr/bin/blockfield-native in data.tar.gz".into()
        })
    }

    #[cfg(target_os = "linux")]
    fn host_elf_machine() -> Result<u16, String> {
        match std::env::consts::ARCH {
            "x86_64" => Ok(62),
            "aarch64" => Ok(183),
            _ => Err("Native updates are not supported on this CPU architecture".into()),
        }
    }

    /// Native ELF gate for `.deb` marker installs (rejects AppImages).
    #[cfg(target_os = "linux")]
    fn validate_binary(bytes: &[u8]) -> Result<(), String> {
        let machine = host_elf_machine()?;
        if bytes.len() < 64
            || &bytes[..4] != b"\x7fELF"
            || bytes[4] != 2
            || bytes[5] != 1
            || u16::from_le_bytes([bytes[18], bytes[19]]) != machine
            || &bytes[8..10] == b"AI"
        {
            return Err(
                "Update must contain a native ELF executable for this CPU, not an AppImage".into(),
            );
        }
        Ok(())
    }

    /// Type-2 AppImage gate for AppImage installs (requires host ELF + `AI\x02`).
    #[cfg(target_os = "linux")]
    fn validate_appimage(bytes: &[u8]) -> Result<(), String> {
        let machine = host_elf_machine()?;
        if bytes.len() as u64 > MAX_PACKAGE_BYTES
            || bytes.len() < 64
            || &bytes[..4] != b"\x7fELF"
            || bytes[4] != 2
            || bytes[5] != 1
            || u16::from_le_bytes([bytes[18], bytes[19]]) != machine
            || &bytes[8..11] != b"AI\x02"
        {
            return Err("Update must be a valid Type-2 AppImage for this CPU".into());
        }
        Ok(())
    }

    /// Inspect only the 64-byte ELF header of `path` to tell AppImages apart
    /// from plain ELF marker binaries without reading the whole file.
    #[cfg(target_os = "linux")]
    fn is_appimage_file(path: &Path) -> bool {
        use std::io::Read as _;
        let Ok(mut file) = std::fs::File::open(path) else {
            return false;
        };
        let mut header = [0u8; 64];
        if file.read_exact(&mut header).is_err() {
            return false;
        }
        validate_appimage(&header).is_ok()
    }

    /// Linked C libraries the new binary needs must already resolve (a reboot
    /// into a broken launcher is worse than refusing the update).
    #[cfg(target_os = "linux")]
    fn ldd_ok(path: &Path) -> Result<(), String> {
        let check = launcher_core::host_env::command("ldd")
            .arg(path)
            .env("LC_ALL", "C")
            .output()
            .map_err(|e| e.to_string())?;
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        );
        if !check.status.success() || diagnostics.contains("not found") {
            return Err(format!(
                "Update requires unavailable system libraries: {diagnostics}"
            ));
        }
        Ok(())
    }

    /// Atomic replace with a `.previous` backup and fsync discipline: a crash
    /// before the final rename leaves the running executable intact.
    #[cfg(target_os = "linux")]
    fn replace_executable(
        bytes: &[u8],
        executable: &Path,
        check_ldd: bool,
    ) -> std::io::Result<std::path::PathBuf> {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let directory = executable
            .parent()
            .ok_or_else(|| std::io::Error::other("No install directory"))?;
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        staged.write_all(bytes)?;
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
        staged.as_file().sync_all()?;
        if check_ldd {
            ldd_ok(staged.path()).map_err(std::io::Error::other)?;
        }
        let backup = tempfile::NamedTempFile::new_in(directory)?;
        std::fs::copy(executable, backup.path())?;
        backup.as_file().sync_all()?;
        let previous = backup_path(executable)?;
        backup.persist(&previous)?;
        staged.persist(executable)?;
        std::fs::File::open(directory)?.sync_all()?;
        Ok(previous)
    }

    #[cfg(target_os = "linux")]
    fn replace_binary(binary: &[u8], executable: &Path) -> std::io::Result<std::path::PathBuf> {
        validate_binary(binary).map_err(std::io::Error::other)?;
        replace_executable(binary, executable, true)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use base64::Engine as _;

        // Throwaway test key (NOT the pinned release key) in the exact
        // production encoding — outer-base64(minisign text), like
        // tauri.conf.json `plugins.updater.pubkey`. The inner second line is
        // b64("Ed" || 0123456789abcdef || ed25519 pubkey), minted for these
        // tests with openssl; the signatures below are its genuine legacy
        // ("Ed") signatures over TEST_DATA.
        const TEST_PUBKEY_PRODUCTION: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxMjM0NTY3ODlBQkNERUYKUldRQkkwVm5pYXZON3pPZFJ5VGN0RDE1ejRobTNDMmpyQXlkcXJNcTcwOWdadkhnR2JlQWxTMDEK";
        const TEST_DATA: &[u8] = b"native self-update test payload v1";
        // outer-base64(minisign text), trusted comment carries version:9.9.9.
        const TEST_SIG_VERSIONED: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHRlc3Qga2V5LCBkbyBub3QgdHJ1c3QKUldRQkkwVm5pYXZONzdkK0VrYTA1R1R4RFY1dXJIWjZQbEc4M3lEYU1ITzRRWGhVVHB1eERzbkhUMDBubmtqanlmdUk0NUtOTm5tK0RBSlgrVHloTGVrYlJBWE4wa0ZaMkFzPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzkwMDAwMDAwCWZpbGU6dGVzdC1wYXlsb2FkCXZlcnNpb246OS45LjkKWnpHTm5ZVUplL1N6V1poV0NTVE9xdE1YRUNnZzNjV3JSQmZaWTkyTkJlcTJJNTk2RkVXZTJnL0VQSms5RS83SzlLUThwbituSVNoUC9zRGJjTm9TRFE9PQ==";
        // Same key and data, trusted comment without a version field.
        const TEST_SIG_UNVERSIONED: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHRlc3Qga2V5LCBkbyBub3QgdHJ1c3QKUldRQkkwVm5pYXZONzdkK0VrYTA1R1R4RFY1dXJIWjZQbEc4M3lEYU1ITzRRWGhVVHB1eERzbkhUMDBubmtqanlmdUk0NUtOTm5tK0RBSlgrVHloTGVrYlJBWE4wa0ZaMkFzPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzkwMDAwMDAwCWZpbGU6dGVzdC1wYXlsb2FkClJaMTdaMDE2eDhKZm8rKzhQVlJycmgwZ1hmM25DdzlJWVBiVHI4Z3F2RHZnTTc2c2JVOVlqSVoreWZWVTlTSUZVekZRU2JXRnVWWGZMWGNsY2ljK0J3PT0=";

        fn check(sig: &str, announced: &str) -> Result<(), String> {
            verify_signature_with_key(TEST_DATA, sig, announced, TEST_PUBKEY_PRODUCTION)
        }

        #[test]
        fn tampered_package_is_rejected() {
            // The genuine signature verifies: the reject cases below fail on
            // the cryptography, not on always-reject.
            assert!(check(TEST_SIG_VERSIONED, "9.9.9").is_ok());
            // One flipped payload byte breaks the signature.
            let mut tampered = TEST_DATA.to_vec();
            tampered[0] ^= 1;
            assert!(
                verify_signature_with_key(
                    &tampered,
                    TEST_SIG_VERSIONED,
                    "9.9.9",
                    TEST_PUBKEY_PRODUCTION
                )
                .is_err()
            );
            // Not base64 at all, and base64 that is not a minisign text.
            assert!(check("!!!", "9.9.9").is_err());
            assert!(
                check(
                    &base64::engine::general_purpose::STANDARD.encode(b"nope"),
                    "9.9.9"
                )
                .is_err()
            );
            // A different key id never verifies our bytes.
            assert!(
                verify_signature_with_key(
                    TEST_DATA,
                    TEST_SIG_VERSIONED,
                    "9.9.9",
                    "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IE9USEVSS0VZClJXUWY2TFJDR0E5aTUzbWxZZWNPNEl6VDUxVEdQcHZXdWNOU0NoMUNCTTBRVGFMbjczWTdHRk8zCg==",
                )
                .is_err()
            );
        }

        #[test]
        fn signed_version_pin_rejects_a_repaired_manifest() {
            // The versioned signature pins 9.9.9: the announced version must match.
            assert!(check(TEST_SIG_VERSIONED, "9.9.9").is_ok());
            assert!(check(TEST_SIG_VERSIONED, "9.9.8").is_err());
            // No version field: nothing to pin (Tauri default behaviour).
            assert!(check(TEST_SIG_UNVERSIONED, "9.9.8").is_ok());
        }

        #[test]
        fn production_pubkey_format_verifies_a_genuine_signature() {
            // The pinned production key is outer-base64(minisign text), not a
            // raw binary-key encoding: a genuine signature made by the test
            // key must verify through that exact encoding.
            assert!(
                verify_signature_with_key(
                    TEST_DATA,
                    TEST_SIG_VERSIONED,
                    "9.9.9",
                    TEST_PUBKEY_PRODUCTION
                )
                .is_ok()
            );
            // The shipped production constant parses the same way (different
            // key, so the test payload itself must not verify).
            assert!(verify_signature(TEST_DATA, TEST_SIG_VERSIONED, "9.9.9").is_err());
        }

        #[test]
        fn restart_uses_the_pre_replace_executable_path() {
            // After the atomic replace, `current_exe()` is the deleted inode:
            // restart must use the path captured before replacing.
            let captured = Path::new("/opt/blockfield/blockfield-launcher");
            let deleted = Path::new("/opt/blockfield/blockfield-launcher (deleted)");
            assert_eq!(
                resolve_restart_path(Some(captured), deleted),
                captured.to_path_buf()
            );
            // Without a capture, fall back to the live path (stripping the
            // Linux deleted suffix).
            assert_eq!(
                resolve_restart_path(None, deleted),
                Path::new("/opt/blockfield/blockfield-launcher").to_path_buf()
            );
            assert_eq!(resolve_restart_path(None, captured), captured.to_path_buf());
        }

        #[test]
        fn windows_installer_hands_off_to_the_os_installer() {
            // The launcher never reports "installed" itself on Windows: the
            // OS installer owns completion (Tauri updater behaviour), so the
            // staged MSI goes through msiexec and anything else runs directly.
            assert!(is_windows_msi(&[
                0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00
            ]));
            assert!(!is_windows_msi(b"MZ fake setup exe"));
            assert_eq!(
                windows_staged_filename(true),
                "blockfield-launcher-update.msi"
            );
            assert_eq!(
                windows_staged_filename(false),
                "blockfield-launcher-update.exe"
            );
            let staged = Path::new("/tmp/blockfield-launcher-update.msi");
            let command = windows_installer_command(staged, true);
            assert_eq!(command.get_program(), "msiexec");
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(args.len(), 5);
            assert_eq!(args[2], "/passive");
            assert_eq!(args[3], "/promptrestart");
            assert_eq!(args[4], "AUTOLAUNCHAPP=True");
            let setup = Path::new("/tmp/blockfield-launcher-update.exe");
            let command = windows_installer_command(setup, false);
            assert_eq!(command.get_program(), setup.as_os_str());
            let setup_args: Vec<_> = command.get_args().collect();
            assert_eq!(setup_args, ["/P", "/UPDATE", "/R"]);
            // A launch failure surfaces as an error, never as "installed".
            assert!(
                std::process::Command::new("/nonexistent/blockfield-installer")
                    .spawn()
                    .map_err(|e| e.to_string())
                    .is_err()
            );
        }

        #[test]
        fn windows_platform_targets_match_install_flavor() {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("blockfield-native.exe");
            std::fs::write(&exe, b"MZ").unwrap();
            let arch = std::env::consts::ARCH;
            let msi_key = format!("windows-{arch}");
            let nsis_key = format!("windows-{arch}-nsis");
            let manifest = serde_json::json!({
                "version": "1.0.32",
                "platforms": {
                    &msi_key: {"url": "https://example.invalid/app.msi", "signature": "eA=="},
                    &nsis_key: {"url": "https://example.invalid/app-setup.exe", "signature": "eA=="},
                }
            })
            .to_string();

            // MSI-only install (no uninstall.exe beside the binary) prefers MSI first.
            let msi_targets = windows_platform_targets(&exe);
            assert_eq!(msi_targets, vec![msi_key.clone(), nsis_key.clone()]);
            let msi_release = check_manifest(&manifest, &msi_targets, "1.0.31")
                .unwrap()
                .unwrap();
            assert_eq!(msi_release.url, "https://example.invalid/app.msi");

            // NSIS install drops uninstall.exe beside the launcher and must stay on NSIS.
            std::fs::write(dir.path().join("uninstall.exe"), b"MZ").unwrap();
            let nsis_targets = windows_platform_targets(&exe);
            assert_eq!(nsis_targets, vec![nsis_key, msi_key]);
            let nsis_release = check_manifest(&manifest, &nsis_targets, "1.0.31")
                .unwrap()
                .unwrap();
            assert_eq!(nsis_release.url, "https://example.invalid/app-setup.exe");
        }

        #[test]
        fn manifest_picks_the_platform_entry_and_compares_versions() {
            let manifest = serde_json::json!({
                "version": "1.0.20",
                "notes": "Fixes",
                "platforms": {
                    "windows-x86_64": {"url": "https://example.invalid/w.msi", "signature": "eA=="},
                    "linux-x86_64-deb": {"url": "https://example.invalid/l.deb", "signature": "c2ln"},
                }
            })
            .to_string();
            let targets = vec!["linux-x86_64-deb".to_string(), "windows-x86_64".to_string()];
            let release = check_manifest(&manifest, &targets, "1.0.19")
                .unwrap()
                .unwrap();
            assert_eq!(release.version, "1.0.20");
            assert_eq!(release.body, "Fixes");
            assert_eq!(release.url, "https://example.invalid/l.deb");
            assert_eq!(release.signature, "c2ln");
            // Up to date and older announced versions stage nothing.
            assert!(
                check_manifest(&manifest, &targets, "1.0.20")
                    .unwrap()
                    .is_none()
            );
            let older = manifest.replace("1.0.20", "1.0.18");
            assert!(
                check_manifest(&older, &targets, "1.0.19")
                    .unwrap()
                    .is_none()
            );
            // First listed target wins.
            let release = check_manifest(
                &manifest,
                &["windows-x86_64".to_string(), "linux-x86_64-deb".to_string()],
                "1.0.19",
            )
            .unwrap()
            .unwrap();
            assert_eq!(release.url, "https://example.invalid/w.msi");
            // Unknown platform, broken JSON and broken versions are errors, not silence.
            assert!(check_manifest(&manifest, &["plan9-ppc".to_string()], "1.0.19").is_err());
            assert!(check_manifest("not json", &targets, "1.0.19").is_err());
            assert!(check_manifest(&manifest, &targets, "bogus").is_err());
            let broken = manifest.replace("1.0.20", "bogus");
            assert!(check_manifest(&broken, &targets, "1.0.19").is_err());
        }

        #[test]
        fn update_endpoint_points_at_latest_release_manifest() {
            assert_eq!(
                UPDATE_ENDPOINT,
                "https://github.com/Blockfield/Blockfield-Launcher/releases/latest/download/latest.json"
            );
        }

        #[test]
        fn native_manifest_drives_updates_against_the_crate_version() {
            // The native build carries its own release-line version, so the
            // channel compares against that, never the Tauri line.
            let current = env!("CARGO_PKG_VERSION");
            let mut next = semver::Version::parse(current).expect("crate semver");
            next.patch += 1;
            let manifest = serde_json::json!({
                "version": next.to_string(),
                "platforms": {
                    "linux-x86_64-deb": {"url": "https://example.invalid/n.deb", "signature": "c2ln"},
                }
            })
            .to_string();
            let targets = vec!["linux-x86_64-deb".to_string()];
            let release = check_manifest(&manifest, &targets, current)
                .unwrap()
                .unwrap();
            assert_eq!(release.version, next.to_string());
            assert_eq!(release.url, "https://example.invalid/n.deb");
            // The announced version already running: no update.
            assert!(
                check_manifest(&manifest, &targets, &next.to_string())
                    .unwrap()
                    .is_none()
            );
        }

        /// One-shot local HTTP stub: answers `status` + `body` once, returns
        /// its URL and the server thread.
        fn serve_once(status: &str, body: &[u8]) -> (String, std::thread::JoinHandle<()>) {
            use std::io::{Read as _, Write as _};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("stub listener");
            let address = listener.local_addr().expect("stub address");
            let body = body.to_vec();
            let status = status.to_string();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("stub accept");
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head);
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(response.as_bytes()).expect("stub head");
                stream.write_all(&body).expect("stub body");
            });
            (format!("http://{address}/latest-native.json"), server)
        }

        fn block_on<F: std::future::Future>(future: F) -> F::Output {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime")
                .block_on(future)
        }

        #[test]
        fn missing_native_manifest_is_quietly_no_update() {
            // No native artifacts published yet: the endpoint answers 404,
            // and the check reports "no update" instead of failing the panel.
            let client = http_client().expect("test client");
            let (url, server) = serve_once("404 Not Found", b"");
            assert_eq!(block_on(fetch_manifest(&client, &url)).unwrap(), None);
            server.join().expect("stub thread");
        }

        #[test]
        fn present_native_manifest_flows_through_fetch() {
            let client = http_client().expect("test client");
            let (url, server) = serve_once("200 OK", b"{\"version\":\"1.0.21\"}");
            assert_eq!(
                block_on(fetch_manifest(&client, &url)).unwrap().as_deref(),
                Some("{\"version\":\"1.0.21\"}")
            );
            server.join().expect("stub thread");
        }

        #[cfg(target_os = "linux")]
        mod linux {
            use super::super::*;
            use std::io::Cursor;

            /// Minimal ar+tar.gz deb carrying the given entries, like the
            /// Tauri `native_update` tests.
            fn package(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
                let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                    Vec::new(),
                    flate2::Compression::default(),
                ));
                for (path, kind, bytes) in entries {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(bytes.len() as u64);
                    header.set_mode(0o755);
                    header.set_entry_type(*kind);
                    header.set_cksum();
                    tar.append_data(&mut header, path, *bytes).unwrap();
                }
                let data = tar.into_inner().unwrap().finish().unwrap();
                let mut ar = ar::Builder::new(Vec::new());
                ar.append(
                    &ar::Header::new(b"data.tar.gz".to_vec(), data.len() as u64),
                    Cursor::new(data),
                )
                .unwrap();
                ar.into_inner().unwrap()
            }

            /// 64-byte ELF header for `machine`, otherwise zeroed.
            fn elf(machine: u16) -> Vec<u8> {
                let mut header = vec![0u8; 64];
                header[..4].copy_from_slice(b"\x7fELF");
                header[4] = 2;
                header[5] = 1;
                header[18..20].copy_from_slice(&machine.to_le_bytes());
                header
            }

            const HOST_MACHINE: u16 = if cfg!(target_arch = "aarch64") {
                183
            } else {
                62
            };
            const FOREIGN_MACHINE: u16 = if cfg!(target_arch = "aarch64") {
                62
            } else {
                183
            };

            #[test]
            fn foreign_arch_payload_is_rejected() {
                // Host CPU passes; anything else is refused before install.
                assert!(validate_binary(&elf(HOST_MACHINE)).is_ok());
                assert!(validate_binary(&elf(FOREIGN_MACHINE)).is_err());
                // AppImage masquerade, truncation and bad magic are refused for .deb installs.
                let mut appimage = elf(HOST_MACHINE);
                appimage[8..11].copy_from_slice(b"AI\x02");
                assert!(validate_binary(&appimage).is_err());
                assert!(validate_appimage(&appimage).is_ok());
                assert!(validate_appimage(&elf(HOST_MACHINE)).is_err());
                assert!(validate_appimage(&elf(FOREIGN_MACHINE)).is_err());
                assert!(validate_binary(&elf(HOST_MACHINE)[..63]).is_err());
                assert!(validate_binary(b"not an elf at all, padding........").is_err());
            }

            #[test]
            fn appimage_install_targets_appimage_and_rolls_back() {
                let dir = tempfile::tempdir().unwrap();
                let appimage = dir.path().join("blockfield-launcher.AppImage");
                let mut v1 = elf(HOST_MACHINE);
                v1[8..11].copy_from_slice(b"AI\x02");
                v1.extend_from_slice(b"SQUASHFS_V1");
                let mut v2 = elf(HOST_MACHINE);
                v2[8..11].copy_from_slice(b"AI\x02");
                v2.extend_from_slice(b"SQUASHFS_V2");
                std::fs::write(&appimage, &v1).unwrap();

                let arch = std::env::consts::ARCH;
                assert_eq!(
                    platform_targets(&appimage).unwrap(),
                    vec![format!("linux-{arch}-appimage"), format!("linux-{arch}")]
                );

                // Non-AppImage bytes must be refused for an AppImage install.
                assert!(install_package(&elf(HOST_MACHINE), &appimage).is_err());
                assert_eq!(std::fs::read(&appimage).unwrap(), v1);

                // Valid Type-2 AppImage replaces in place with a .previous backup.
                install_package(&v2, &appimage).unwrap();
                assert_eq!(std::fs::read(&appimage).unwrap(), v2);
                assert_eq!(std::fs::read(backup_path(&appimage).unwrap()).unwrap(), v1);

                // Rollback restores the backed-up AppImage.
                rollback(&appimage).unwrap();
                assert_eq!(std::fs::read(&appimage).unwrap(), v1);
            }

            #[test]
            fn rollback_restores_the_previous_binary() {
                let directory = tempfile::tempdir().unwrap();
                let executable = directory.path().join("blockfield-launcher");
                let old = std::fs::read("/bin/true").unwrap();
                let new = std::fs::read("/bin/false").unwrap();
                std::fs::write(&executable, &old).unwrap();
                // No backup yet: rollback refuses instead of writing garbage.
                assert!(rollback(&executable).is_err());
                std::fs::write(directory.path().join(MARKER), b"1\n").unwrap();
                // Install stages the new binary and backs up the old one.
                replace_binary(&new, &executable).unwrap();
                assert_eq!(std::fs::read(&executable).unwrap(), new);
                assert_eq!(
                    std::fs::read(directory.path().join("blockfield-launcher.previous")).unwrap(),
                    old
                );
                // A failed update leaves garbage behind; rollback revives the backup.
                std::fs::write(&executable, b"broken").unwrap();
                rollback(&executable).unwrap();
                assert_eq!(std::fs::read(&executable).unwrap(), old);
                // A corrupt backup is never installed.
                std::fs::write(
                    directory.path().join("blockfield-launcher.previous"),
                    b"broken",
                )
                .unwrap();
                assert!(rollback(&executable).is_err());
                assert_eq!(std::fs::read(&executable).unwrap(), old);
            }

            #[test]
            fn deb_extract_keeps_only_the_native_executable() {
                let binary = std::fs::read("/bin/true").unwrap();
                let deb = package(&[
                    ("usr/share/ignored", tar::EntryType::Regular, b"ignore"),
                    (
                        "usr/bin/blockfield-launcher",
                        tar::EntryType::Regular,
                        &binary,
                    ),
                ]);
                assert_eq!(extract_binary(&deb).unwrap(), binary);
                let deb = package(&[
                    ("usr/share/ignored", tar::EntryType::Regular, b"ignore"),
                    (
                        "usr/bin/blockfield-native",
                        tar::EntryType::Regular,
                        &binary,
                    ),
                ]);
                assert_eq!(extract_binary(&deb).unwrap(), binary);
                let deb = package(&[
                    (
                        "usr/bin/blockfield-native",
                        tar::EntryType::Regular,
                        &binary,
                    ),
                    (
                        "usr/bin/blockfield-launcher",
                        tar::EntryType::Regular,
                        &binary,
                    ),
                ]);
                assert!(extract_binary(&deb).is_err());
                assert!(extract_binary(b"not a deb").is_err());
                let deb = package(&[("usr/bin/blockfield-launcher", tar::EntryType::Symlink, b"")]);
                assert!(extract_binary(&deb).is_err());
                // Duplicate data.tar.gz must be rejected even if the first had no binary.
                let empty_tar = {
                    let tar = tar::Builder::new(flate2::write::GzEncoder::new(
                        Vec::new(),
                        flate2::Compression::default(),
                    ));
                    tar.into_inner().unwrap().finish().unwrap()
                };
                let good_tar = {
                    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                        Vec::new(),
                        flate2::Compression::default(),
                    ));
                    let mut header = tar::Header::new_gnu();
                    header.set_size(binary.len() as u64);
                    header.set_mode(0o755);
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_cksum();
                    tar.append_data(&mut header, "usr/bin/blockfield-native", binary.as_slice())
                        .unwrap();
                    tar.into_inner().unwrap().finish().unwrap()
                };
                let mut dup_ar = ar::Builder::new(Vec::new());
                dup_ar
                    .append(
                        &ar::Header::new(b"data.tar.gz".to_vec(), empty_tar.len() as u64),
                        Cursor::new(empty_tar),
                    )
                    .unwrap();
                dup_ar
                    .append(
                        &ar::Header::new(b"data.tar.gz".to_vec(), good_tar.len() as u64),
                        Cursor::new(good_tar),
                    )
                    .unwrap();
                assert_eq!(
                    extract_binary(&dup_ar.into_inner().unwrap()).unwrap_err(),
                    "Duplicate update payload"
                );
                let mut appimage = binary.clone();
                appimage[8..11].copy_from_slice(b"AI\x02");
                assert!(validate_binary(&appimage).is_err());
            }
        }
    }
}

pub fn default_data() -> crate::UpdateData {
    crate::UpdateData {
        phase: "checking".into(),
        progress_unit: "bytes".into(),
        operation: "BLOCKFIELD".into(),
        patch: tr!("ПАТЧ …", "ПАТЧ …", "PATCH …").into(),
        description: tr!(
            "Лаунчер скачает обновления и проверит файлы игры. Дождись завершения перед запуском.",
            "Лаунчер завантажить оновлення й перевірить файли гри. Дочекайся завершення перед запуском.",
            "The launcher downloads updates and checks the game files. Wait until it finishes before launching."
        )
        .into(),
        downloaded: units::size(0).into(),
        total: units::size(0).into(),
        remaining: "—".into(),
        speed: "—".into(),
        mirror_name: "—".into(),
        step0: 1,
        log: ModelRc::default(),
        game_phase: "idle".into(),
        ..Default::default()
    }
}

pub fn default_launcher_data() -> crate::LauncherUpdateData {
    crate::LauncherUpdateData {
        phase: "idle".into(),
        current_version: launcher_version().into(),
        ..Default::default()
    }
}

/// One place for panel phase changes: any non-error phase drops a stale error.
fn set_panel_phase(data: &mut crate::LauncherUpdateData, phase: &str) {
    data.phase = phase.into();
    if phase != "error" {
        data.error = "".into();
        data.error_raw = "".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn core_retry_outcomes_follow_the_tauri_flow() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let version = || VersionCheckResult {
            needs_update: false,
            remote_version: "2.75".into(),
            installed_version: "2.75".into(),
            mirror: "https://mirror.blockfield.pro/pack".into(),
            file_count: 0,
            total_size: 0,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::apply_retry_outcome(&app, super::RetryOutcome::UpToDate(version()));
        let data = app.get_update_data();
        assert_eq!(data.phase, "uptodate");
        assert_eq!((data.step0, data.step1, data.step2), (2, 2, 2));
        assert_eq!(data.progress, 100.0);
        assert_eq!(data.mirror_name, "mirror.blockfield.pro");
        super::apply_retry_outcome(&app, super::RetryOutcome::Complete(version()));
        let data = app.get_update_data();
        assert_eq!(data.phase, "complete");
        assert_eq!((data.step0, data.step1, data.step2), (2, 2, 2));
        super::apply_retry_outcome(
            &app,
            super::RetryOutcome::CheckFailed("manifest down".into()),
        );
        let data = app.get_update_data();
        assert_eq!(data.phase, "error");
        // Tauri ErrorDetail: friendly message up front, raw behind the spoiler.
        assert_eq!(data.error, "Не удалось проверить обновление пака.");
        assert_eq!(data.error_raw, "manifest down");
        assert_eq!(data.step0, 1);
        super::apply_retry_outcome(
            &app,
            super::RetryOutcome::DownloadFailed {
                remote_version: "2.75".into(),
                error: "connection reset".into(),
            },
        );
        let data = app.get_update_data();
        assert_eq!(data.phase, "error");
        assert_eq!(data.error, "Не удалось скачать обновление пака.");
        assert_eq!(data.error_raw, "connection reset");
        assert_eq!((data.step0, data.step1), (2, 1));
        assert_eq!(
            super::host_of("https://mirror.blockfield.pro/pack"),
            "mirror.blockfield.pro"
        );
        assert_eq!(
            super::host_of("mirror.blockfield.pro"),
            "mirror.blockfield.pro"
        );
    }
    #[test]
    fn download_start_arms_cancel_mid_download() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        // A fresh retry sits in checking: cancel must not arm there.
        super::reset_for_run(&app);
        let mut data = app.get_update_data();
        assert_eq!(data.phase, "checking");
        assert!(!super::try_begin_cancel(&mut data));
        // The install starting moves to downloading: cancel becomes reachable.
        let version = VersionCheckResult {
            needs_update: true,
            remote_version: "2.75".into(),
            installed_version: "2.74".into(),
            mirror: "https://mirror.blockfield.pro/pack".into(),
            file_count: 0,
            total_size: 0,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::mark_download_started(&app, &version);
        let mut data = app.get_update_data();
        assert_eq!(data.phase, "downloading");
        assert!(data.can_cancel);
        assert_eq!(data.mirror_name, "mirror.blockfield.pro");
        assert!(super::try_begin_cancel(&mut data));
        assert!(!data.can_cancel);
        assert!(!data.status_message.is_empty());
        // Second cancel is a no-op once disarmed.
        assert!(!super::try_begin_cancel(&mut data));
    }
    #[test]
    fn launcher_version_is_compile_time() {
        assert!(!super::launcher_version().is_empty());
    }

    #[test]
    fn launcher_version_is_on_the_release_line() {
        // The native channel compares against the crate version, so the
        // crate carries the release line (never 0.1.0 while Tauri is 1.x).
        let version = semver::Version::parse(super::launcher_version()).expect("launcher semver");
        assert!(
            version >= semver::Version::new(1, 0, 0),
            "native self-update check would see Tauri 1.x as newer: {version}"
        );
    }
    #[test]
    fn busy_guard_clears_on_drop() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        let busy = Arc::new(AtomicBool::new(true));
        let guard = super::ClearBusy::new(&app, busy.clone());
        assert!(busy.load(Ordering::SeqCst));
        assert!(super::active_run().load(Ordering::SeqCst));
        assert!(app.get_update_busy());
        drop(guard);
        assert!(!busy.load(Ordering::SeqCst));
        assert!(!super::active_run().load(Ordering::SeqCst));
    }

    #[test]
    fn unsupported_install_message_is_not_masked() {
        // F23: Linux non-AppImage/non-marker message stays visible up front.
        let mut data = default_launcher_data();
        super::set_panel_error(&mut data, super::UNSUPPORTED_INSTALL_MSG.into());
        assert_eq!(data.error, super::unsupported_install_message());
        assert_eq!(data.error_raw, "");
        // Other errors still map through friendly_error with raw preserved.
        super::set_panel_error(&mut data, "boom".into());
        assert_eq!(
            data.error,
            "Не удалось проверить или установить обновление лаунчера."
        );
        assert_eq!(data.error_raw, "boom");
    }

    #[test]
    fn checked_at_stamp_includes_date_and_time() {
        // F25: ru-RU locale format dd.mm.yyyy, hh:mm:ss.
        let value = super::checked_at_stamp();
        assert_eq!(value.len(), 20, "unexpected format: {value}");
        let bytes = value.as_bytes();
        assert_eq!(bytes[2], b'.');
        assert_eq!(bytes[5], b'.');
        assert_eq!(&value[10..12], ", ");
        assert_eq!(bytes[14], b':');
        assert_eq!(bytes[17], b':');
    }

    #[test]
    fn footer_update_label_matches_tauri_phases() {
        let mut data = default_launcher_data();
        assert_eq!(super::footer_update_label(&data), "");
        data.phase = "checking".into();
        assert_eq!(super::footer_update_label(&data), "Проверка…");
        data.phase = "available".into();
        data.update_version = "2.0.2".into();
        assert_eq!(super::footer_update_label(&data), "Доступна 2.0.2");
        data.phase = "downloading".into();
        data.has_total = false;
        assert_eq!(super::footer_update_label(&data), "Загрузка…");
        data.has_total = true;
        data.percent = 42;
        assert_eq!(super::footer_update_label(&data), "Загрузка 42%");
        data.phase = "verifying".into();
        assert_eq!(super::footer_update_label(&data), "Проверка подписи…");
        data.phase = "installing".into();
        assert_eq!(super::footer_update_label(&data), "Установка…");
        data.phase = "error".into();
        assert_eq!(super::footer_update_label(&data), "Ошибка обновления");
        data.installed = true;
        assert_eq!(super::footer_update_label(&data), "Перезапустить");
    }
    #[test]
    fn review_r8_cancelled_download_shows_cancel_copy_and_dim_log() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        super::apply_retry_outcome(&app, super::RetryOutcome::Cancelled("2.75".into()));
        let data = app.get_update_data();
        assert_eq!(data.phase, "cancelled");
        assert_eq!(data.error, "Скачанные файлы сохранены.");
        assert_eq!(data.error_raw, "");
        assert_eq!((data.step0, data.step1), (2, 1));
        let last = data
            .log
            .row_data(data.log.row_count().saturating_sub(1))
            .expect("cancel log line");
        assert_eq!(last.msg, "Загрузка отменена.");
        assert_eq!(last.tone, 2);
    }

    #[test]
    fn a_stopped_download_restarts_only_for_a_newer_version() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let mut data = app.get_main_data();
        data.phase = "idle".into();
        app.set_main_data(data);
        app.set_active(1);
        let retries = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = retries.clone();
        app.on_update_retry(move || counter.set(counter.get() + 1));
        let version = |remote: &str| VersionCheckResult {
            needs_update: true,
            remote_version: remote.into(),
            installed_version: "2.74".into(),
            mirror: String::new(),
            file_count: 10,
            total_size: 4096,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        for outcome in [
            super::RetryOutcome::Cancelled("2.75".into()),
            super::RetryOutcome::DownloadFailed {
                remote_version: "2.75".into(),
                error: "timeout".into(),
            },
        ] {
            retries.set(0);
            super::visited_flag().store(true, Ordering::SeqCst);
            super::apply_retry_outcome(&app, outcome);
            super::apply_version_patch(&app, &version("2.75"));
            assert_eq!(retries.get(), 0);
            super::apply_version_patch(&app, &version("2.76"));
            assert_eq!(retries.get(), 1);
        }
        super::forget_stopped_download();
        super::visited_flag().store(false, Ordering::SeqCst);
    }

    #[test]
    fn review_r10_mirror_reverts_to_manifest_host_on_runtime_status() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let _active = super::enter_active_run();
        let version = VersionCheckResult {
            needs_update: true,
            remote_version: "2.75".into(),
            installed_version: "2.74".into(),
            mirror: "https://mirror.blockfield.pro/pack".into(),
            file_count: 10,
            total_size: 4096,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::mark_download_started(&app, &version);
        super::apply_mirror(
            &app,
            &DownloadMirrorPayload {
                name: "Gcore CDN".into(),
                speed: Some("4.1".into()),
            },
        );
        let data = app.get_update_data();
        assert_eq!(data.mirror_name, "Gcore CDN");
        assert_eq!(data.mirror_speed, "4.1 МБ/с");
        assert_eq!(data.speed, "—");

        // Files-mode progress and zero-speed bytes packet keep mirror_speed intact.
        super::apply_progress(
            &app,
            &DownloadProgressPayload::files("mods/a.jar".into(), 1, 10),
        );
        let data = app.get_update_data();
        assert_eq!(data.speed, "—");
        assert_eq!(data.mirror_speed, "4.1 МБ/с");

        let mut bytes_zero = DownloadProgressPayload::files("mods/a.jar".into(), 1, 10);
        bytes_zero.unit = ProgressUnit::Bytes;
        bytes_zero.total_bytes_downloaded = 512;
        bytes_zero.total_bytes_all = 4096;
        bytes_zero.speed_bytes_per_sec = 0;
        super::apply_progress(&app, &bytes_zero);
        let data = app.get_update_data();
        assert_eq!(data.speed, "—");
        assert_eq!(data.mirror_speed, "4.1 МБ/с");

        let runtime = LauncherStatusPayload {
            phase: "runtime",
            message: "Подготовка Minecraft".into(),
            cancelable: true,
        };
        super::apply_status(&app, &runtime);
        let data = app.get_update_data();
        assert_eq!(
            data.mirror_name, "Gcore CDN",
            "parallel runtime status keeps active pack mirror visible while downloading"
        );

        let ready = LauncherStatusPayload {
            phase: "ready",
            message: "Игра готова к запуску".into(),
            cancelable: false,
        };
        super::apply_status(&app, &ready);
        let data = app.get_update_data();
        assert_eq!(
            data.mirror_name, "mirror.blockfield.pro",
            "ready status must revert mirror_name to manifest host"
        );
        assert_eq!(data.mirror_speed, "");
    }

    #[test]
    fn progress_source_follows_the_file_without_resetting_speed() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let _active = super::enter_active_run();
        let version = VersionCheckResult {
            needs_update: true,
            remote_version: "2.85".into(),
            installed_version: "2.84".into(),
            mirror: "https://blockfield.pro/pack".into(),
            file_count: 10,
            total_size: 4096,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::mark_download_started(&app, &version);
        super::apply_mirror(
            &app,
            &DownloadMirrorPayload {
                name: "Cloudflare R2".into(),
                speed: Some("18.2".into()),
            },
        );
        let mut r2_progress = DownloadProgressPayload::files("mods/blockfield.jar".into(), 1, 10);
        r2_progress.unit = ProgressUnit::Bytes;
        r2_progress.total_bytes_downloaded = 1024;
        r2_progress.total_bytes_all = 4096;
        r2_progress.speed_bytes_per_sec = 2 * 1024 * 1024;
        r2_progress.source = Some("Cloudflare R2".into());
        super::apply_progress(&app, &r2_progress);
        let data = app.get_update_data();
        assert_eq!(data.mirror_name, "Cloudflare R2");
        assert_eq!(data.mirror_speed, "18.2 МБ/с");
        assert_eq!(data.speed, "—", "one sample is not a speed yet");

        // Switching to a licensed mod hosted on Modrinth CDN updates the
        // displayed source and drops the unrelated R2 probe speed while keeping
        // live throughput intact.
        let mut modrinth = DownloadProgressPayload::files("mods/VanillaBackport.jar".into(), 2, 10);
        modrinth.unit = ProgressUnit::Bytes;
        modrinth.total_bytes_downloaded = 2048;
        modrinth.total_bytes_all = 4096;
        modrinth.speed_bytes_per_sec = 2 * 1024 * 1024;
        modrinth.source = Some("cdn.modrinth.com".into());
        modrinth.network_bytes = 2 * 1024 * 1024;
        super::apply_progress(&app, &modrinth);
        assert_eq!(
            app.get_update_data().current_file,
            "mods/blockfield.jar",
            "a file name stays long enough to read"
        );
        super::refresh_figures(&app, Instant::now() + std::time::Duration::from_secs(1));
        let data = app.get_update_data();
        assert_eq!(data.current_file, "mods/VanillaBackport.jar");
        assert_eq!(data.mirror_name, "cdn.modrinth.com");
        assert_eq!(data.mirror_speed, "");
        assert!(data.speed.ends_with("МБ/с"), "{}", data.speed);

        let ready = LauncherStatusPayload {
            phase: "ready",
            message: "Игра готова к запуску".into(),
            cancelable: false,
        };
        super::apply_status(&app, &ready);
        let data = app.get_update_data();
        assert_eq!(data.mirror_name, "blockfield.pro");
    }

    #[test]
    fn clash_c4_invalidate_sync_resets_visited_and_clears_patch() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        // Process-global run flag: establish the no-active-run precondition
        // (Windows runs lib tests highly parallel; a leaked flag flakes this).
        super::active_run().store(false, Ordering::SeqCst);
        super::visited_flag().store(true, Ordering::SeqCst);
        let mut data = app.get_update_data();
        data.patch = "ПАТЧ 2.75".into();
        app.set_update_data(data);
        super::invalidate_sync(&app);
        assert!(!super::visited_flag().load(Ordering::SeqCst));
        assert_eq!(app.get_update_data().patch, "ПАТЧ …");
    }

    #[test]
    fn review_r12_complete_after_files_mode_restores_total_size() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let mut data = app.get_update_data();
        data.progress_unit = "files".into();
        data.downloaded = "0 Б".into();
        data.total = "0 Б".into();
        app.set_update_data(data);
        let version = VersionCheckResult {
            needs_update: true,
            remote_version: "2.75".into(),
            installed_version: "2.74".into(),
            mirror: "https://mirror.blockfield.pro/pack".into(),
            file_count: 4,
            total_size: 2048,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::apply_retry_outcome(&app, super::RetryOutcome::Complete(version));
        let data = app.get_update_data();
        assert_eq!(data.progress_unit, "bytes");
        assert_eq!(data.downloaded, "2 КБ");
        assert_eq!(data.total, "2 КБ");
        assert_eq!(data.remaining, "—");
    }

    #[test]
    fn clash_c5_probe_with_newer_remote_resyncs_idle_update_screen() {
        use std::{cell::Cell, rc::Rc};
        let _serial = crate::main_ops::test_serial();
        // Same process-global isolation as clash_c4 above.
        super::active_run().store(false, Ordering::SeqCst);
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let rt = crate::runtime::new().unwrap();
        let temp_dir = std::env::temp_dir().join(format!("bf-c5-probe-{}", std::process::id()));
        let downloader = Arc::new(launcher_net::download::Downloader::new(
            Arc::new(|_| {}),
            Arc::new(|_, _| {}),
            launcher_net::download::noop_guard_sink(),
        ));
        let state = Arc::new(LauncherAppState {
            cancel_flag: downloader.cancel_flag.clone(),
            downloader,
            pack: tokio::sync::RwLock::new(None),
            config: tokio::sync::RwLock::new(launcher_core::config::LauncherConfig::default()),
            app_data_dir: temp_dir.clone(),
            game: Arc::new(launcher_core::game::GameState::new(|_| {})),
            operation: tokio::sync::Mutex::new(()),
            events: Arc::new(|_| {}),
        });
        super::attach_core(&app, state, rt.handle().clone());
        let v1 = VersionCheckResult {
            needs_update: false,
            remote_version: "2.75".into(),
            installed_version: "2.75".into(),
            mirror: "https://mirror.blockfield.pro/pack".into(),
            file_count: 1,
            total_size: 1024,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::apply_retry_outcome(&app, super::RetryOutcome::UpToDate(v1));
        app.set_active(1);
        let mut main = app.get_main_data();
        main.phase = "idle".into();
        app.set_main_data(main);
        let retried = Rc::new(Cell::new(false));
        let retried_flag = retried.clone();
        app.on_update_retry(move || retried_flag.set(true));
        let v2 = VersionCheckResult {
            needs_update: true,
            remote_version: "2.76".into(),
            installed_version: "2.75".into(),
            mirror: "https://mirror.blockfield.pro/pack".into(),
            file_count: 2,
            total_size: 2048,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::apply_version_patch(&app, &v2);
        assert!(
            retried.get(),
            "Clash #5: newer remote_version on idle UpdateScreen must trigger resync"
        );

        for outcome in [
            super::RetryOutcome::Cancelled("2.76".into()),
            super::RetryOutcome::DownloadFailed {
                remote_version: "2.76".into(),
                error: "connection reset".into(),
            },
        ] {
            super::apply_retry_outcome(&app, outcome);
            retried.set(false);
            for tab in [1, 0] {
                app.set_active(tab);
                super::apply_version_patch(&app, &v2);
                assert!(
                    !retried.get(),
                    "a stopped download never restarts by itself"
                );
                assert!(super::visited_flag().load(Ordering::SeqCst));
            }
        }
        app.set_active(1);
        let v3 = VersionCheckResult {
            remote_version: "2.77".into(),
            ..v2
        };
        super::apply_version_patch(&app, &v3);
        assert!(retried.get(), "a newer version may start again");
        super::forget_stopped_download();
        rt.shutdown_timeout(std::time::Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn real_check_start_uses_live_clock_and_real_versions() {
        // D7: a real (non-fixture) check start must stamp the local time like
        // Tauri UpdateScreen timestamp() and carry the real versions. The
        // fixed "12:00:0x"/"2.75"/"2.74" lines live in fixtures:: only.
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        // Real initial state, no fixtures: Tauri's exact pre-version patch
        // placeholder and an empty log.
        app.set_update_data(super::default_data());
        assert_eq!(app.get_update_data().patch, "ПАТЧ …");
        assert_eq!(app.get_update_data().log.row_count(), 0);
        let before: String = chrono::Local::now().format("%H:%M:%S").to_string();
        super::reset_for_run(&app);
        let after: String = chrono::Local::now().format("%H:%M:%S").to_string();
        let data = app.get_update_data();
        let first = data.log.iter().next().expect("check-start log line");
        assert_eq!(first.msg, "Подключение к серверу обновлений…");
        assert!(
            first.ts.as_str() == before || first.ts.as_str() == after,
            "check-start stamp must be the local time, got {}",
            first.ts
        );
        // Distinctive versions: nothing fixture-like may leak into real data.
        let version = VersionCheckResult {
            needs_update: true,
            remote_version: "9.97".into(),
            installed_version: "9.96".into(),
            mirror: "https://mirror.blockfield.pro/pack".into(),
            file_count: 4,
            total_size: 2048,
            java: None,
            java_ok: true,
            loader_ok: true,
        };
        super::mark_download_started(&app, &version);
        super::apply_retry_outcome(&app, super::RetryOutcome::UpToDate(version));
        let data = app.get_update_data();
        assert_eq!(data.patch, "ПАТЧ 9.97");
        let mut text = data.patch.to_string();
        for line in data.log.iter() {
            text.push('\n');
            text.push_str(line.msg.as_str());
        }
        assert!(text.contains("9.97") && text.contains("9.96"));
        for banned in ["12:00:0", "2.75", "2.74"] {
            assert!(
                !text.contains(banned),
                "real update data leaks fixture text {banned}: {text}"
            );
        }
        // The fixed lines still exist for goldens/captures, in fixtures only.
        let golden = crate::fixtures::checking_log();
        assert_eq!(golden.iter().next().expect("golden line").ts, "12:00:01");
    }

    #[test]
    fn fixture_transitions_follow_the_tauri_flow() {
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        crate::fixtures::apply_main(&app, "main", "default").unwrap();
        crate::fixtures::apply_update(&app, "error").unwrap();
        attach_fixtures(&app);
        // Retry resets an error to checking with a fresh first step.
        app.invoke_update_retry();
        let data = app.get_update_data();
        assert_eq!(data.phase, "checking");
        assert_eq!(
            (data.step0, data.step1, data.step2, data.step3),
            (1, 0, 0, 0)
        );
        // Cancel is a no-op outside a cancelable download.
        app.invoke_update_cancel();
        assert_eq!(app.get_update_data().phase, "checking");
        // Cancel stays callable: invoking twice settles on cancelled, never moves.
        crate::fixtures::apply_update(&app, "default").unwrap();
        app.invoke_update_cancel();
        assert_eq!(app.get_update_data().phase, "cancelled");
        app.invoke_update_cancel();
        assert_eq!(app.get_update_data().phase, "cancelled");
        // Launch is a no-op until the pack is complete.
        app.invoke_update_launch();
        assert!(!app.get_update_data().launching);
        crate::fixtures::apply_update(&app, "complete").unwrap();
        app.invoke_update_launch();
        assert!(app.get_update_data().launching);
        assert_eq!(app.get_update_data().phase, "launching");
        // A failed launch is retried as a launch, not as another update.
        crate::fixtures::apply_update(&app, "error").unwrap();
        app.invoke_update_launch();
        assert_eq!(app.get_update_data().phase, "error");
        crate::fixtures::apply_update(&app, "launch-error").unwrap();
        app.invoke_update_launch();
        let data = app.get_update_data();
        assert_eq!(data.phase, "launching");
        assert!(!data.launch_failed);
        assert_eq!(data.error, "");
        // Launcher panel: check exposes the staged update, install finishes it.
        crate::fixtures::apply_launcher_update(&app, "idle").unwrap();
        app.invoke_launcher_check();
        assert_eq!(app.get_launcher_update_data().phase, "available");
        app.invoke_launcher_install();
        let panel = app.get_launcher_update_data();
        assert!(panel.installed);
        assert_eq!(panel.phase, "installed");
        app.invoke_launcher_restart();
        assert_eq!(app.get_launcher_update_data().phase, "restarting");
        // Fresh defaults carry no stale phase: a new panel starts idle.
        let fresh = crate::update::default_launcher_data();
        assert_eq!(fresh.phase, "idle");
        // A prior panel error clears on the next successful transition.
        crate::fixtures::apply_launcher_update(&app, "error").unwrap();
        assert_ne!(app.get_launcher_update_data().error, "");
        app.invoke_launcher_check();
        let panel = app.get_launcher_update_data();
        assert_eq!(panel.phase, "available");
        assert_eq!(panel.error, "");
        crate::fixtures::apply_launcher_update(&app, "error").unwrap();
        app.invoke_launcher_install();
        let panel = app.get_launcher_update_data();
        assert_eq!(panel.phase, "installed");
        assert_eq!(panel.error, "");
    }

    #[test]
    fn weighted_progress_is_monotonic_clamps_totals_and_handles_zero_wire() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let _active = super::enter_active_run();
        let mut data = app.get_update_data();
        data.phase = "downloading".into();
        app.set_update_data(data);

        // 1. Prepare phase (0..5%): stats show "—", current_file shows active step.
        super::apply_sync_progress(
            &app,
            &SyncProgressPayload {
                stage: SyncStage::Prepare,
                item: "mods/core.jar".into(),
                done: 50,
                total: 100,
                has_network_bytes: true,
            },
        );
        let data = app.get_update_data();
        assert!((data.progress - 2.5).abs() < 0.01);
        assert_eq!(data.current_file, "mods/core.jar");
        assert_eq!(data.downloaded, "—");
        assert_eq!(data.remaining, "—");
        assert_eq!(data.speed, "—");

        // 2. Network phase (5..97%): real bytes shown; total_bytes_all expansion never decreases progress.
        let mut p1 = DownloadProgressPayload::files("mods/a.jar".into(), 1, 2);
        p1.unit = ProgressUnit::Bytes;
        p1.total_bytes_downloaded = 500;
        p1.total_bytes_all = 1000;
        let mut unplanned = p1.clone();
        unplanned.total_known = false;
        super::apply_progress(&app, &unplanned);
        assert!(
            (app.get_update_data().progress - 2.5).abs() < 0.01,
            "an incomplete total must not move the bar"
        );
        super::apply_progress(&app, &p1);
        super::refresh_figures(&app, Instant::now() + transfer::REFRESH);
        let data = app.get_update_data();
        assert!((data.progress - 51.0).abs() < 0.01);
        assert_eq!(data.remaining, "500 Б");
        assert_eq!(data.downloaded, "500 Б");
        assert_eq!(data.total, "1000 Б");

        // Parallel branch expands grand_total to 4000 (fraction drops 50% -> 15%): bar stays >= 51%.
        let mut p2 = p1.clone();
        p2.total_bytes_downloaded = 600;
        p2.total_bytes_all = 4000;
        super::apply_progress(&app, &p2);
        assert!(app.get_update_data().progress >= 51.0);

        // Even if a broken payload reports downloaded > total, UI clamps total >= downloaded.
        let mut p3 = p1.clone();
        p3.total_bytes_downloaded = 5000;
        p3.total_bytes_all = 4000;
        super::apply_progress(&app, &p3);
        let data = app.get_update_data();
        assert_eq!(data.downloaded, data.total);
        assert!((data.progress - 97.0).abs() < 0.01);

        // 3. Apply phase (97..99%): keeps the volume, drops the speed, moves strictly forward.
        super::apply_sync_progress(
            &app,
            &SyncProgressPayload {
                stage: SyncStage::Apply,
                item: "Финальная проверка файлов".into(),
                done: 90,
                total: 100,
                has_network_bytes: true,
            },
        );
        let data = app.get_update_data();
        assert!(data.progress > 98.0 && data.progress < 100.0);
        assert_eq!(data.downloaded, "5 КБ");
        assert_eq!(data.total, "5 КБ");
        assert_eq!(data.remaining, "0 КБ");
        assert_eq!(data.speed, "—");

        // 4. Zero-wire CAS run: 0..65% Prepare/CAS + 65..99% Apply, strictly monotonic.
        super::reset_weighted_progress();
        super::apply_sync_progress(
            &app,
            &SyncProgressPayload {
                stage: SyncStage::Prepare,
                item: "mods/cas.jar".into(),
                done: 100,
                total: 100,
                has_network_bytes: false,
            },
        );
        assert!((app.get_update_data().progress - 65.0).abs() < 0.01);
        super::apply_sync_progress(
            &app,
            &SyncProgressPayload {
                stage: SyncStage::Apply,
                item: "Очистка кеша".into(),
                done: 50,
                total: 100,
                has_network_bytes: false,
            },
        );
        let data = app.get_update_data();
        assert!((data.progress - 82.0).abs() < 0.01);
        assert_eq!(data.downloaded, "—");
    }

    fn idle_state() -> Arc<LauncherAppState> {
        let downloader = Arc::new(launcher_net::download::Downloader::new(
            Arc::new(|_| {}),
            Arc::new(|_, _| {}),
            launcher_net::download::noop_guard_sink(),
        ));
        Arc::new(LauncherAppState {
            cancel_flag: downloader.cancel_flag.clone(),
            downloader,
            pack: tokio::sync::RwLock::new(None),
            config: tokio::sync::RwLock::new(launcher_core::config::LauncherConfig::default()),
            app_data_dir: std::env::temp_dir()
                .join(format!("bf-launcher-claim-{}", std::process::id())),
            game: Arc::new(launcher_core::game::GameState::new(|_| {})),
            operation: tokio::sync::Mutex::new(()),
            events: Arc::new(|_| {}),
        })
    }

    #[test]
    fn launcher_replacement_is_refused_while_other_work_runs() {
        let _serial = crate::main_ops::test_serial();
        super::active_run().store(false, Ordering::SeqCst);
        let state = idle_state();

        let claim = super::claim_idle_launcher(&state).unwrap();
        assert!(state.begin_operation().is_err());
        drop(claim);

        let operation = state.begin_operation().unwrap();
        assert_eq!(
            super::claim_idle_launcher(&state).unwrap_err(),
            super::LauncherBusy::Operation
        );
        drop(operation);

        let sync = super::enter_active_run();
        assert_eq!(
            super::claim_idle_launcher(&state).unwrap_err(),
            super::LauncherBusy::Operation
        );
        drop(sync);

        let game = state.game.begin().unwrap();
        assert_eq!(
            super::claim_idle_launcher(&state).unwrap_err(),
            super::LauncherBusy::Game
        );
        drop(game);
        assert!(super::claim_idle_launcher(&state).is_ok());
    }

    #[test]
    fn finished_download_waits_for_a_short_operation() {
        let _serial = crate::main_ops::test_serial();
        super::active_run().store(false, Ordering::SeqCst);
        let state = idle_state();
        let runtime = crate::runtime::new().unwrap();
        let (held, holding) = std::sync::mpsc::channel();
        let holder = state.clone();
        runtime.spawn(async move {
            let _operation = holder.begin_operation().unwrap();
            held.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });
        holding.recv().unwrap();
        assert!(super::claim_idle_launcher(&state).is_err());
        assert!(
            runtime
                .block_on(super::claim_launcher_after_download(&state))
                .is_ok()
        );
    }

    #[test]
    fn launcher_restart_waits_for_operations_and_unsaved_settings() {
        let _serial = crate::main_ops::test_serial();
        super::active_run().store(false, Ordering::SeqCst);
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        crate::fixtures::apply(&app);
        let runtime = crate::runtime::new().unwrap();
        let state = idle_state();
        super::attach_core(&app, state.clone(), runtime.handle().clone());
        let pending = super::active_launcher_pending()
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        *pending.installed_exe.lock().unwrap() = Some("/nonexistent/blockfield-launcher".into());
        let mut data = super::default_launcher_data();
        data.phase = "installed".into();
        data.installed = true;
        super::set_launcher_data(&app, data);

        let operation = state.begin_operation().unwrap();
        app.invoke_launcher_restart();
        let refused = app.get_launcher_update_data();
        assert_eq!(refused.phase, "error");
        assert_eq!(refused.error, "Дождись завершения текущей операции.");
        drop(operation);

        app.set_show_main(true);
        app.global::<crate::SettingsForm>().set_dirty(true);
        app.invoke_launcher_restart();
        assert_eq!(app.get_unsaved_action(), "launcher-restart");
        assert_ne!(app.get_launcher_update_data().phase, "restarting");
    }

    #[test]
    fn silent_launcher_check_updates_state_and_preserves_installed_and_errors() {
        let _serial = crate::main_ops::test_serial();
        i_slint_backend_testing::init_no_event_loop();
        let app = crate::AppWindow::new().unwrap();
        let pending = super::LauncherPending::default();
        let release = super::self_update::Release {
            version: "2.1.0".into(),
            body: "New launcher release".into(),
            url: "https://example.invalid/launcher".into(),
            signature: "sig".into(),
        };

        // Finding a release updates panel + footer and clears any earlier check error.
        let mut initial = super::default_launcher_data();
        initial.phase = "error".into();
        initial.error = "old error".into();
        super::set_launcher_data(&app, initial);
        super::apply_launcher_check_outcome(&app, &pending, Ok(Some(release.clone())), true);
        let data = app.get_launcher_update_data();
        assert_eq!(data.phase, "available");
        assert_eq!(data.update_version, "2.1.0");
        assert_eq!(data.error, "");
        assert_eq!(app.get_update_label(), "Доступна 2.1.0");
        assert_eq!(*pending.release.lock().unwrap(), Some(release.clone()));

        // Transient error on a silent check leaves the known available state untouched.
        super::apply_launcher_check_outcome(&app, &pending, Err("offline".into()), true);
        assert_eq!(app.get_launcher_update_data().phase, "available");
        assert_eq!(app.get_update_label(), "Доступна 2.1.0");

        // Up-to-date result transitions cleanly to current and drops the staged release.
        super::apply_launcher_check_outcome(&app, &pending, Ok(None), true);
        assert_eq!(app.get_launcher_update_data().phase, "current");
        assert_eq!(app.get_update_label(), "");
        assert!(pending.release.lock().unwrap().is_none());

        // Active download/install or already-installed update is never clobbered.
        for active_phase in ["downloading", "verifying", "installing"] {
            let mut active = app.get_launcher_update_data();
            active.phase = active_phase.into();
            active.installed = false;
            super::set_launcher_data(&app, active);
            super::apply_launcher_check_outcome(&app, &pending, Ok(Some(release.clone())), true);
            assert_eq!(app.get_launcher_update_data().phase, active_phase);
            assert!(pending.release.lock().unwrap().is_none());
        }
        let mut installed = app.get_launcher_update_data();
        installed.phase = "installed".into();
        installed.installed = true;
        super::set_launcher_data(&app, installed);
        super::apply_launcher_check_outcome(&app, &pending, Ok(Some(release)), true);
        assert_eq!(app.get_launcher_update_data().phase, "installed");
        assert_eq!(app.get_update_label(), "Перезапустить");
    }
}
