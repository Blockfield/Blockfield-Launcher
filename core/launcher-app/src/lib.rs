//! Tauri-independent home of the launcher's shared state and event seam.
//!
//! Phase 2 of the native migration: [`LauncherAppState`] and its payload types
//! moved here unchanged from `src-tauri/src/commands.rs`. The Tauri adapter
//! (`src-tauri`) re-exports them, so every call site compiles unchanged, and maps
//! [`LauncherEvent`] back to today's exact event names and payloads. The later
//! Slint app uses the same state and sink with a different adapter.

use launcher_core::config::{ClientProfile, LauncherConfig};
use launcher_core::game::{GameState, GameStatus};
use launcher_net::download::{DownloadProgressPayload, Downloader};
use launcher_net::pack::{JavaInfo, LauncherInfo, PackMeta};
use launcher_net::pack_sync::SyncStage;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard, RwLock};

pub mod status_ops;

/// Shared application state, moved unchanged from the Tauri adapter except for
/// the added [`EventSink`]: core and shell observe the same events.
pub struct LauncherAppState {
    /// No outer mutex — Downloader uses atomics internally for cancel flag and progress.
    pub downloader: Arc<Downloader>,
    pub pack: RwLock<Option<PackState>>,
    pub config: RwLock<LauncherConfig>,
    pub app_data_dir: PathBuf,
    /// Direct handle to the atomic cancel flag so cancel_download can set it
    /// without any lock contention.
    pub cancel_flag: Arc<AtomicBool>,
    pub game: Arc<GameState>,
    pub operation: Mutex<()>,
    /// Where status/progress/game/room/account events go; the shell maps each
    /// variant back to today's exact event name and payload.
    pub events: EventSink,
}

/// What `check_modpack_version` learned about the hosted pack, bound to the
/// profile it was checked for so an update cannot install it into the other
/// profile's game directory after a profile switch.
#[derive(Clone)]
pub struct PackState {
    pub profile: ClientProfile,
    pub info: LauncherInfo,
    pub meta: PackMeta,
}

pub use launcher_net::account::GameIdentity;

pub mod ops;
pub mod presence;
pub mod rooms;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionCheckResult {
    pub needs_update: bool,
    pub remote_version: String,
    pub installed_version: String,
    pub mirror: String,
    pub file_count: usize,
    pub total_size: u64,
    pub java: Option<JavaInfo>,
    pub java_ok: bool,
    pub loader_ok: bool,
}

/// Payload of today's `launcher://status` event, identical serde shape.
#[derive(Clone, Debug, Serialize)]
pub struct LauncherStatusPayload {
    pub phase: &'static str,
    pub message: String,
    pub cancelable: bool,
}

/// Mirror line forwarded from the pack installer; today's `download://mirror`
/// payload is `{"name", "speed"}` with null speed when unknown.
#[derive(Clone, Debug, Serialize)]
pub struct DownloadMirrorPayload {
    pub name: String,
    pub speed: Option<String>,
}

/// Non-network pack-sync stage progress for the unified weighted progress bar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgressPayload {
    pub stage: SyncStage,
    pub item: String,
    pub done: usize,
    pub total: usize,
    pub has_network_bytes: bool,
}

/// One backend-to-frontend event, a variant per event name emitted today.
#[derive(Clone, Debug)]
pub enum LauncherEvent {
    Status(LauncherStatusPayload),
    DownloadProgress(DownloadProgressPayload),
    SyncProgress(SyncProgressPayload),
    DownloadMirror(DownloadMirrorPayload),
    GameStatus(GameStatus),
    RoomPending,
    AccountExpired,
}

/// Event observer; the shell adapter maps each variant to today's exact event
/// name and payload, the native app to its own UI updates.
pub type EventSink = Arc<dyn Fn(LauncherEvent) + Send + Sync>;

/// Error when a second launcher operation starts while one runs. Byte-identical
/// to today's `download_modpack`/`verify_files`/`launch_game` error.
pub const OPERATION_BUSY_MESSAGE: &str = "Another launcher operation is in progress";

impl LauncherAppState {
    /// Holds the single-operation lock; fails with today's exact busy string.
    pub fn begin_operation(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.operation
            .try_lock()
            .map_err(|_| OPERATION_BUSY_MESSAGE.to_string())
    }

    /// Skin and account server from the loaded pack, if it names one.
    pub async fn skins_base(&self) -> Option<String> {
        let pack = self.pack.read().await;
        pack.as_ref().and_then(|pack| pack.info.skins.clone())
    }

    /// Builds a status event with today's exact payload shape.
    pub fn status_event(
        phase: &'static str,
        message: impl Into<String>,
        cancelable: bool,
    ) -> LauncherEvent {
        LauncherEvent::Status(LauncherStatusPayload {
            phase,
            message: message.into(),
            cancelable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_gate_rejects_a_second_operation_and_frees_on_drop() {
        let state = ops::test_state(PathBuf::new(), LauncherConfig::default());
        let _first = state.begin_operation().unwrap();
        assert_eq!(
            state.begin_operation().unwrap_err(),
            "Another launcher operation is in progress"
        );
        drop(_first);
        assert!(state.begin_operation().is_ok());
    }
}
