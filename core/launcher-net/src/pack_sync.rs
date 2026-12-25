//! Native Rust modpack sync engine replacing external JVM `packwiz-installer.jar`.
//!
//! Responsibilities:
//! - Unified local state (`.blockfield-pack-state.json`) with one-time migration from legacy
//!   `packwiz.json` (pruning removed mods and deleting obsolete `packwiz-installer*.jar`).
//! - Fast `stat` check on launch/version-check; forced full parallel re-hash + CAS self-heal
//!   on explicit `verify_files`.
//! - Shared CAS materialization (hardlink for immutable files, copy for `preserve`/`game_mutable`).
//! - Content-addressed `small-files.tar.gz` bundle extraction when >= 10 small files are missing.
//! - Largest-first (LPT) scheduling, ZIP-boundary single-range delta assembly (`<= 10` ranges),
//!   and 4-stream parallel single-range downloads for full files `>= 16 MiB`.
//! - Streaming hash verification inline on download (zero post-download disk re-reads) and
//!   direct `installed_files` ownership recording + CAS LRU GC.

use crate::cas;
use crate::chunk_delta::{
    assemble_file, find_delta_base, plan_delta, FileChunkSpec, DEFAULT_MAX_DELTA_RANGES,
    DEFAULT_MAX_MERGE_GAP,
};
use crate::download::{Downloader, TotalHold};
use crate::installed_files::{self, valid_relative};
use crate::pack_manifest::{
    candidate_urls_for_file, candidate_urls_for_small_bundle, fetch_chunk_index,
    fetch_manifest_and_mirrors, PackManifestFile, ResolvedMirror, SmallBundleMeta,
};
use futures_util::StreamExt;
use launcher_core::tr;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

pub const PACK_STATE_FILE: &str = ".blockfield-pack-state.json";
const LEGACY_PACKWIZ_JSON: &str = "packwiz.json";
const LEGACY_HASH_CACHE: &str = ".blockfield-pack-hash-cache.json";
const LEGACY_INSTALLER_JAR: &str = "packwiz-installer.jar";
const LEGACY_BOOTSTRAP_JAR: &str = "packwiz-installer-bootstrap.jar";

/// Use `small-files.tar.gz` when at least this many small direct files are missing/changed.
pub const SMALL_BUNDLE_THRESHOLD: usize = 10;
/// Use 4-stream parallel single-range download for full downloads >= 16 MiB (R2 Class B budget).
pub const PARALLEL_RANGE_MIN_BYTES: u64 = 16 * 1024 * 1024;
pub const PARALLEL_RANGE_STREAMS: usize = 4;
/// Minimum headroom required on disk before writing pack files.
const MIN_FREE_SPACE_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum uncompressed small bundle size guard (256 MiB).
const MAX_SMALL_BUNDLE_UNCOMPRESSED: u64 = 256 * 1024 * 1024;

/// Time given to asking sources for sizes missing from a legacy manifest.
const SIZE_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

pub type MirrorSink = Arc<dyn Fn(String, Option<String>) + Send + Sync>;
pub type PackStatusSink = Arc<dyn Fn(&'static str, &str, bool) + Send + Sync>;

/// Non-network pack sync phase for the unified weighted progress bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncStage {
    /// Manifest, mirror selection, local disk scan, CAS preparation, chunk index & delta planning.
    Prepare,
    /// Local application: bundle extraction, delta assembly, pruning, state save, verification.
    Apply,
}

/// Local-stage progress callback `(stage, item, done, total, has_network_bytes)`.
pub type SyncProgressSink = Arc<dyn Fn(SyncStage, &str, usize, usize, bool) + Send + Sync>;

/// No-op [`SyncProgressSink`] for tests and benchmarks.
pub fn noop_sync_progress_sink() -> SyncProgressSink {
    Arc::new(|_, _, _, _, _| {})
}

/// Throttles high-frequency local file-loop progress callbacks to ~40 ms while always
/// emitting the first and final item of a loop.
struct LocalProgressThrottle {
    sink: SyncProgressSink,
    last_emit: std::sync::Mutex<Option<std::time::Instant>>,
}

impl LocalProgressThrottle {
    fn new(sink: SyncProgressSink) -> Self {
        Self {
            sink,
            last_emit: std::sync::Mutex::new(None),
        }
    }

    fn emit_now(
        &self,
        stage: SyncStage,
        item: &str,
        done: usize,
        total: usize,
        has_network_bytes: bool,
    ) {
        *self.last_emit.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
        (self.sink)(stage, item, done, total, has_network_bytes);
    }

    fn emit_throttled(
        &self,
        stage: SyncStage,
        item: &str,
        done: usize,
        total: usize,
        has_network_bytes: bool,
        force: bool,
    ) {
        let should = if force {
            true
        } else {
            let mut guard = self.last_emit.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            match *guard {
                Some(prev)
                    if now.duration_since(prev)
                        < std::time::Duration::from_millis(
                            crate::download::PROGRESS_EMIT_INTERVAL_MS,
                        ) =>
                {
                    false
                }
                _ => {
                    *guard = Some(now);
                    true
                }
            }
        };
        if should {
            if force {
                *self.last_emit.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(std::time::Instant::now());
            }
            (self.sink)(stage, item, done, total, has_network_bytes);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackLocalState {
    pub schema: u32,
    pub version: String,
    pub index_hash: String,
    pub files: BTreeMap<String, LocalFileEntry>,
    /// Obsolete files whose deletion failed on a previous sync and must be retried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_removals: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalFileEntry {
    pub size: u64,
    pub mtime_ns: u128,
    pub sha256: String,
    #[serde(default)]
    pub preserve: bool,
}

#[derive(Debug, Default, Clone)]
pub struct PackSyncReport {
    pub total_files: usize,
    pub downloaded_files: usize,
    pub delta_files: usize,
    pub cas_hits: usize,
    pub used_small_bundle: bool,
    pub bytes_downloaded: u64,
    pub bytes_saved_by_delta: u64,
    pub bytes_saved_by_cas: u64,
    pub pruned_files: usize,
}

pub struct PackSyncOptions<'a> {
    pub game_dir: &'a Path,
    pub app_data_dir: &'a Path,
    pub pack_url: &'a str,
    pub expected_version: &'a str,
    pub expected_index_hash: &'a str,
    pub expected_minecraft: &'a str,
    pub expected_loader: Option<&'a str>,
    pub downloader: &'a Downloader,
    pub on_mirror: MirrorSink,
    pub on_status: PackStatusSink,
    pub on_progress: SyncProgressSink,
    /// When true (`verify_files`), force-rehash existing files before syncing and evict corrupt CAS.
    pub force_verify: bool,
    /// Released once the pack volume is in the shared total.
    pub total_hold: Option<TotalHold>,
}

fn file_stat_basic(path: &Path) -> Option<(u128, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime_ns, meta.len()))
}

fn is_mutable_file(rel: &str, preserve: bool) -> bool {
    preserve || installed_files::is_game_mutable(rel)
}

pub fn load_local_state(game_dir: &Path) -> Option<PackLocalState> {
    let data = fs::read(game_dir.join(PACK_STATE_FILE)).ok()?;
    let state: PackLocalState = serde_json::from_slice(&data).ok()?;
    (state.schema == 1).then_some(state)
}

fn save_local_state(game_dir: &Path, state: &PackLocalState) -> Result<(), String> {
    let path = game_dir.join(PACK_STATE_FILE);
    let partial = crate::download::partial_path(&path);
    let bytes = serde_json::to_vec(state)
        .map_err(|e| format!("Failed to serialize {PACK_STATE_FILE}: {e}"))?;
    fs::write(&partial, bytes)
        .map_err(|e| format!("Failed to write {}: {e}", partial.display()))?;
    crate::download::activate_partial(&partial, &path)
        .map_err(|e| format!("Failed to activate {}: {e}", path.display()))
}

/// Read legacy `packwiz.json` file paths (for one-time migration & pruning obsolete mods).
fn legacy_packwiz_paths(game_dir: &Path) -> Vec<String> {
    let Ok(data) = fs::read(game_dir.join(LEGACY_PACKWIZ_JSON)) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&data) else {
        return Vec::new();
    };
    json.get("cachedFiles")
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.values()
                .filter_map(|v| {
                    v.get("cachedLocation")
                        .and_then(|p| p.as_str())
                        .filter(|p| valid_relative(p))
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve `rel` inside `game_dir`, rejecting traversal and any symlink along
/// existing ancestor directories or at the target leaf (CWE-59).
fn safe_pack_path(game_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    if !valid_relative(rel) {
        return Err(format!("Unsafe pack path: {rel}"));
    }
    let mut cur = game_dir.to_path_buf();
    for segment in rel.split('/') {
        cur.push(segment);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refused symlinked pack path: {} (component {segment})",
                    rel
                ));
            }
        }
    }
    Ok(cur)
}

/// Fast local check of `.blockfield-pack-state.json` (falls back to legacy `packwiz.json`
/// via `installed_files::legacy_pack_check_status` only when native state does not exist).
/// Returns `(has_state, bad_relative_paths)`.
pub fn check_installed_pack(
    game_dir: &Path,
    app_data_dir: &Path,
    force_hash: bool,
) -> (bool, Vec<String>) {
    let state_path = game_dir.join(PACK_STATE_FILE);
    let state_exists = fs::symlink_metadata(&state_path).is_ok();
    let Some(state) = load_local_state(game_dir) else {
        if state_exists {
            // Corrupt/unparseable native state: fail closed (triggers repair) without recursing.
            return (false, Vec::new());
        }
        return installed_files::legacy_pack_check_status(game_dir, app_data_dir);
    };
    if state.files.is_empty() {
        return (false, Vec::new());
    }
    let cas_root = cas::cas_root_for(game_dir);
    let entries: Vec<(&String, &LocalFileEntry)> = state.files.iter().collect();
    let mut bad = Vec::new();
    let mut to_hash: Vec<(String, PathBuf, String)> = Vec::new();

    for (rel, entry) in entries {
        if !valid_relative(rel) {
            continue;
        }
        if is_mutable_file(rel, entry.preserve) {
            continue;
        }
        let Ok(path) = safe_pack_path(game_dir, rel) else {
            bad.push(rel.clone());
            continue;
        };
        let Some((mtime_ns, size)) = file_stat_basic(&path) else {
            bad.push(rel.clone());
            continue;
        };
        if !force_hash && mtime_ns == entry.mtime_ns && size == entry.size {
            continue;
        }
        if entry.size > 0 && size != entry.size {
            bad.push(rel.clone());
            continue;
        }
        if !entry.sha256.is_empty() {
            to_hash.push((rel.clone(), path, entry.sha256.clone()));
        }
    }

    if !to_hash.is_empty() {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(to_hash.len())
            .min(16);
        let cursor = AtomicUsize::new(0);
        let failed: Vec<(String, String)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let items = &to_hash;
                let cursor_ref = &cursor;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let i = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some((rel, path, expected)) = items.get(i) else {
                            break;
                        };
                        let ok = Downloader::sha256_file(path)
                            .is_ok_and(|actual| actual.eq_ignore_ascii_case(expected));
                        if !ok {
                            local.push((rel.clone(), expected.clone()));
                        }
                    }
                    local
                }));
            }
            let mut all = Vec::new();
            for h in handles {
                if let Ok(mut chunk) = h.join() {
                    all.append(&mut chunk);
                }
            }
            all
        });
        for (rel, expected_sha) in failed {
            if force_hash {
                // Evict corrupt CAS entry without deleting the installed file before a replacement is ready.
                let _ = cas::verify_or_evict(&cas_root, &expected_sha);
            }
            bad.push(rel);
        }
    }
    for stale in &state.pending_removals {
        if valid_relative(stale) && game_dir.join(stale).exists() {
            bad.push(stale.clone());
        }
    }
    (true, bad)
}

#[cfg(unix)]
fn detach_hardlink_if_shared(path: &Path) -> Option<(u128, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.nlink() <= 1 {
        return None;
    }
    static DETACH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = DETACH_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".detach-{}-{seq}", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    let mut reader = fs::File::open(path).ok()?;
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .ok()?;
    if std::io::copy(&mut reader, &mut writer).is_err() || fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    file_stat_basic(path)
}

#[cfg(not(unix))]
fn detach_hardlink_if_shared(_path: &Path) -> Option<(u128, u64)> {
    None
}

/// Check if an entry on disk already matches the target manifest entry without re-downloading.
fn disk_entry_matches(
    game_dir: &Path,
    entry: &PackManifestFile,
    prev_state: Option<&PackLocalState>,
    force_verify: bool,
) -> Option<(u128, u64, String)> {
    let path = safe_pack_path(game_dir, &entry.path).ok()?;
    let (mut mtime_ns, mut size) = file_stat_basic(&path)?;
    if entry.preserve {
        // If a previously immutable hardlinked file transitioned to preserve=true,
        // detach it into a private copy so player edits never mutate CAS or sibling profiles.
        if let Some((new_mtime, new_size)) = detach_hardlink_if_shared(&path) {
            mtime_ns = new_mtime;
            size = new_size;
        }
        // Preserved user configs stay untouched whenever the file already exists on disk.
        let sha = prev_state
            .and_then(|s| s.files.get(&entry.path))
            .map(|e| e.sha256.clone())
            .unwrap_or_else(|| entry.sha256.clone());
        return Some((mtime_ns, size, sha));
    }
    if entry.size > 0 && size != entry.size {
        return None;
    }
    if !force_verify {
        if let Some(prev) = prev_state.and_then(|s| s.files.get(&entry.path)) {
            if prev.mtime_ns == mtime_ns
                && prev.size == size
                && !entry.sha256.is_empty()
                && prev.sha256.eq_ignore_ascii_case(&entry.sha256)
            {
                return Some((mtime_ns, size, entry.sha256.clone()));
            }
        }
    }
    // Verify hash on disk against declared digest (including legacy md5).
    let ok = match entry.hash_format.as_str() {
        "sha512" => Downloader::sha512_file(&path)
            .is_ok_and(|actual| actual.eq_ignore_ascii_case(&entry.hash)),
        "sha256" => Downloader::sha256_file(&path)
            .is_ok_and(|actual| actual.eq_ignore_ascii_case(&entry.hash)),
        "sha1" => Downloader::sha1_file(&path)
            .is_ok_and(|actual| actual.eq_ignore_ascii_case(&entry.hash)),
        "md5" => {
            Downloader::md5_file(&path).is_ok_and(|actual| actual.eq_ignore_ascii_case(&entry.hash))
        }
        _ => false,
    };
    if !ok {
        return None;
    }
    let sha256 = if !entry.sha256.is_empty() {
        entry.sha256.clone()
    } else {
        Downloader::sha256_file(&path).ok()?
    };
    Some((mtime_ns, size, sha256))
}

/// Synchronize `game_dir` to the remote modpack natively in Rust.
pub async fn sync_pack(opts: PackSyncOptions<'_>) -> Result<PackSyncReport, String> {
    if opts.downloader.cancel_flag.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }
    fs::create_dir_all(opts.game_dir).map_err(|e| format!("Failed to create game dir: {e}"))?;
    let cas_root = cas::cas_root_for(opts.game_dir);

    let progress = Arc::new(LocalProgressThrottle::new(opts.on_progress.clone()));
    progress.emit_now(SyncStage::Prepare, "pack-manifest.json", 5, 100, true);
    (opts.on_status)(
        "modpack",
        tr!(
            "Загрузка манифеста пака",
            "Завантаження маніфесту пака",
            "Downloading the pack manifest"
        ),
        true,
    );
    let (manifest, mirrors, base_dir) = fetch_manifest_and_mirrors(
        opts.pack_url,
        opts.expected_version,
        opts.expected_index_hash,
        opts.expected_minecraft,
        opts.expected_loader,
        opts.downloader.client(),
    )
    .await?;
    if opts.downloader.cancel_flag.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }

    let primary_mirror = if let Some(primary) = mirrors.first() {
        (opts.on_mirror)(primary.name.clone(), primary.speed_mb_s.clone());
        primary.name.clone()
    } else {
        let fallback_host = crate::download::source_label_for_url(&base_dir)
            .unwrap_or_else(|| "blockfield.pro".to_string());
        (opts.on_mirror)(fallback_host.clone(), None);
        fallback_host
    };
    progress.emit_now(SyncStage::Prepare, &primary_mirror, 15, 100, true);

    let prev_state = load_local_state(opts.game_dir);
    let mut report = PackSyncReport {
        total_files: manifest.files.len(),
        ..Default::default()
    };

    // 1. Scan local disk & discover CAS candidates (stat-only CAS probe so we know exact
    // network wire bytes before heavy CAS verify/copy).
    let game_dir_owned = opts.game_dir.to_path_buf();
    let cas_root_owned = cas_root.clone();
    let prev_clone = prev_state.clone();
    let manifest_files = manifest.files.clone();
    let force_verify = opts.force_verify;
    let cancel_for_scan = opts.downloader.cancel_flag.clone();
    let scan_progress = progress.clone();

    struct ScanResult {
        satisfied: BTreeMap<String, LocalFileEntry>,
        cas_candidates: Vec<PackManifestFile>,
        missing: Vec<PackManifestFile>,
        corrupt_found: Vec<String>,
    }

    let scan = tokio::task::spawn_blocking(move || -> Result<ScanResult, String> {
        let mut satisfied = BTreeMap::new();
        let mut cas_candidates = Vec::new();
        let mut missing = Vec::new();
        let mut corrupt_found = Vec::new();
        let total = manifest_files.len().max(1);

        for (idx, entry) in manifest_files.into_iter().enumerate() {
            if cancel_for_scan.load(Ordering::SeqCst) {
                return Err("Download cancelled".to_string());
            }
            if entry.side == "server" {
                continue;
            }
            let pct = 15 + (60 * (idx + 1) / total);
            scan_progress.emit_throttled(
                SyncStage::Prepare,
                &entry.path,
                pct,
                100,
                true,
                idx == 0 || idx + 1 == total,
            );
            let dest = safe_pack_path(&game_dir_owned, &entry.path)?;
            if let Some((mtime_ns, size, sha256)) =
                disk_entry_matches(&game_dir_owned, &entry, prev_clone.as_ref(), force_verify)
            {
                // Keep CAS warm for cross-profile sharing (Game <-> Workshop) without extra disk space.
                if !is_mutable_file(&entry.path, entry.preserve)
                    && !sha256.is_empty()
                    && !cas::has_object(&cas_root_owned, &sha256, size)
                {
                    let _ = cas::ingest_existing(&cas_root_owned, &dest, &sha256);
                }
                satisfied.insert(
                    entry.path.clone(),
                    LocalFileEntry {
                        size,
                        mtime_ns,
                        sha256,
                        preserve: entry.preserve,
                    },
                );
                continue;
            }

            if force_verify && dest.is_file() {
                // Keep the existing file until a verified replacement is activated; only evict bad CAS.
                corrupt_found.push(entry.path.clone());
                if !entry.sha256.is_empty() {
                    let _ = cas::verify_or_evict(&cas_root_owned, &entry.sha256);
                }
            }

            if !entry.sha256.is_empty()
                && cas::has_object(&cas_root_owned, &entry.sha256, entry.size)
            {
                cas_candidates.push(entry);
                continue;
            }

            missing.push(entry);
        }
        Ok(ScanResult {
            satisfied,
            cas_candidates,
            missing,
            corrupt_found,
        })
    })
    .await
    .map_err(|e| format!("Pack scan task failed: {e}"))??;

    let mut new_state_files = scan.satisfied;
    let mut newly_written_paths = HashSet::new();
    if !scan.corrupt_found.is_empty() {
        log::info!(
            "[pack-sync] repairing {} damaged files",
            scan.corrupt_found.len()
        );
    }

    // 2. Partition missing files into small-bundle candidates vs individual/large files.
    let (missing_small, mut missing_large): (Vec<PackManifestFile>, Vec<PackManifestFile>) =
        scan.missing.into_iter().partition(|f| f.in_small_bundle);

    let use_small_bundle =
        manifest.small_bundle.is_some() && missing_small.len() >= SMALL_BUNDLE_THRESHOLD;
    if !use_small_bundle {
        missing_large.extend(missing_small.clone());
    }

    // Check if the small-files bundle archive is already cached in CAS before computing wire bytes
    // so cached bundles never inflate grand_total with bytes that won't be fetched over the network.
    let bundle_cached_path = if use_small_bundle {
        let b = manifest.small_bundle.as_ref().unwrap();
        let cas_root_check = cas_root.clone();
        let sha = b.sha256.clone();
        let size = b.size;
        tokio::task::spawn_blocking(move || {
            if cas::has_object(&cas_root_check, &sha, size)
                && cas::verify_or_evict(&cas_root_check, &sha)
            {
                cas::object_path(&cas_root_check, &sha)
            } else {
                None
            }
        })
        .await
        .unwrap_or(None)
    } else {
        None
    };

    // Check available disk space before starting heavy downloads.
    let needed_disk_bytes: u64 = missing_large.iter().map(|f| f.size).sum::<u64>()
        + if use_small_bundle {
            manifest
                .small_bundle
                .as_ref()
                .map_or(0, |b| b.size.saturating_mul(4))
        } else {
            0
        };
    if let Ok(avail) = fs2::available_space(opts.game_dir) {
        if avail < needed_disk_bytes.saturating_add(MIN_FREE_SPACE_BYTES) {
            return Err(tr!(
                "Недостаточно места на диске для установки пака.",
                "Недостатньо місця на диску для встановлення пака.",
                "Not enough disk space to install the pack."
            )
            .to_string());
        }
    }

    // 3. Lazily fetch `pack-chunks.bin` ONLY when a chunked missing file has a local delta base.
    let delta_candidates: Vec<(String, PathBuf)> = missing_large
        .iter()
        .filter(|f| f.chunked && !f.sha256.is_empty())
        .filter_map(|f| {
            find_delta_base(opts.game_dir, &f.path).map(|base| (f.sha256.clone(), base))
        })
        .collect();

    let chunk_map: HashMap<String, FileChunkSpec> = if !delta_candidates.is_empty() {
        if let Some(meta) = manifest.chunk_index.as_ref() {
            progress.emit_now(SyncStage::Prepare, "pack-chunks.bin", 80, 100, true);
            match fetch_chunk_index(&base_dir, meta, opts.downloader.client()).await {
                Ok(map) => map,
                Err(err) => {
                    log::warn!("[pack-sync] chunk index unavailable, using full downloads: {err}");
                    HashMap::new()
                }
            }
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };

    let delta_base_by_sha: HashMap<String, PathBuf> = delta_candidates.into_iter().collect();

    // Plan deltas up front so grand_total accurately reflects real wire bytes!
    let mut delta_plans: HashMap<String, crate::chunk_delta::DeltaPlan> = HashMap::new();
    if !chunk_map.is_empty() {
        let mut plan_inputs = Vec::new();
        for f in &missing_large {
            if let (Some(spec), Some(base_path)) =
                (chunk_map.get(&f.sha256), delta_base_by_sha.get(&f.sha256))
            {
                // Verify chunk index file_size matches manifest entry size before planning/fetching.
                if f.size == 0 || spec.file_size == f.size {
                    plan_inputs.push((
                        f.path.clone(),
                        f.sha256.clone(),
                        base_path.clone(),
                        spec.clone(),
                    ));
                }
            }
        }
        if !plan_inputs.is_empty() {
            let delta_progress = progress.clone();
            let planned = tokio::task::spawn_blocking(move || {
                let mut out = HashMap::new();
                let total = plan_inputs.len().max(1);
                for (i, (path, sha, base, spec)) in plan_inputs.into_iter().enumerate() {
                    let pct = 82 + (14 * (i + 1) / total);
                    delta_progress.emit_throttled(
                        SyncStage::Prepare,
                        &path,
                        pct,
                        100,
                        true,
                        i == 0 || i + 1 == total,
                    );
                    if let Ok(Some(plan)) = plan_delta(
                        &base,
                        &spec,
                        DEFAULT_MAX_MERGE_GAP,
                        DEFAULT_MAX_DELTA_RANGES,
                    ) {
                        out.insert(sha, plan);
                    }
                }
                out
            })
            .await
            .unwrap_or_default();
            delta_plans = planned;
        }
    }

    // Compute exact remaining wire bytes before CAS materialization so 0-wire updates
    // scale CAS progress smoothly across 0-65% instead of stalling at 0% or jumping.
    let bundle_wire_bytes = if use_small_bundle && bundle_cached_path.is_none() {
        manifest.small_bundle.as_ref().map_or(0, |b| b.size)
    } else {
        0
    };
    let mut large_wire_bytes: u64 = missing_large
        .iter()
        .map(|f| {
            delta_plans
                .get(&f.sha256)
                .map_or(f.size, |plan| plan.bytes_to_fetch)
        })
        .sum();
    let mut unknown_size_network = missing_large
        .iter()
        .any(|f| !delta_plans.contains_key(&f.sha256) && f.size == 0);
    let mut has_network_bytes = (bundle_wire_bytes + large_wire_bytes) > 0
        || unknown_size_network
        || opts.downloader.grand_total() > 0;

    // Materialize verified CAS hits (any corrupt CAS object falls back to missing_large).
    if !scan.cas_candidates.is_empty() {
        let cas_candidates = scan.cas_candidates;
        let game_dir_cas = opts.game_dir.to_path_buf();
        let cas_root_mat = cas_root.clone();
        let cancel_for_cas = opts.downloader.cancel_flag.clone();
        let cas_progress = progress.clone();
        let cas_has_net = has_network_bytes;

        struct CasMatResult {
            satisfied: Vec<(String, LocalFileEntry)>,
            fallback_missing: Vec<PackManifestFile>,
            bytes_saved: u64,
        }

        let cas_res = tokio::task::spawn_blocking(move || -> Result<CasMatResult, String> {
            let mut satisfied = Vec::with_capacity(cas_candidates.len());
            let mut fallback_missing = Vec::new();
            let mut bytes_saved = 0u64;
            let total = cas_candidates.len().max(1);
            for (idx, entry) in cas_candidates.into_iter().enumerate() {
                if cancel_for_cas.load(Ordering::SeqCst) {
                    return Err("Download cancelled".to_string());
                }
                let (pct, net_flag) = if cas_has_net {
                    (97 + (3 * (idx + 1) / total), true)
                } else {
                    // 0-wire CAS restore maps 15..65% seamlessly via Prepare(25..100, false).
                    (25 + (75 * (idx + 1) / total), false)
                };
                cas_progress.emit_throttled(
                    SyncStage::Prepare,
                    &entry.path,
                    pct,
                    100,
                    net_flag,
                    idx == 0 || idx + 1 == total,
                );
                let dest = safe_pack_path(&game_dir_cas, &entry.path)?;
                if cas::verify_or_evict(&cas_root_mat, &entry.sha256) {
                    let materialized = if is_mutable_file(&entry.path, entry.preserve) {
                        cas::materialize_mutable(&cas_root_mat, &entry.sha256, &dest)
                    } else {
                        cas::materialize_immutable(&cas_root_mat, &entry.sha256, &dest)
                    };
                    if matches!(materialized, Ok(true)) {
                        cas::touch(&cas_root_mat, &entry.sha256);
                        if let Some((mtime_ns, size)) = file_stat_basic(&dest) {
                            bytes_saved += size;
                            satisfied.push((
                                entry.path.clone(),
                                LocalFileEntry {
                                    size,
                                    mtime_ns,
                                    sha256: entry.sha256.clone(),
                                    preserve: entry.preserve,
                                },
                            ));
                            continue;
                        }
                    }
                }
                fallback_missing.push(entry);
            }
            Ok(CasMatResult {
                satisfied,
                fallback_missing,
                bytes_saved,
            })
        })
        .await
        .map_err(|e| format!("CAS materialization task failed: {e}"))??;

        report.cas_hits = cas_res.satisfied.len();
        report.bytes_saved_by_cas = cas_res.bytes_saved;
        for (path, entry) in cas_res.satisfied {
            newly_written_paths.insert(path.clone());
            new_state_files.insert(path, entry);
        }
        if !cas_res.fallback_missing.is_empty() {
            for f in cas_res.fallback_missing {
                if f.size == 0 {
                    unknown_size_network = true;
                } else {
                    large_wire_bytes += f.size;
                }
                missing_large.push(f);
            }
            has_network_bytes = (bundle_wire_bytes + large_wire_bytes) > 0
                || unknown_size_network
                || opts.downloader.grand_total() > 0;
        }
    }

    opts.downloader
        .add_grand_total(bundle_wire_bytes + large_wire_bytes);
    let unsized_files: Vec<PackManifestFile> = missing_large
        .iter()
        .filter(|f| f.size == 0 && !delta_plans.contains_key(&f.sha256))
        .cloned()
        .collect();
    opts.downloader
        .expect_unknown_sizes(unsized_files.iter().filter_map(|f| {
            safe_pack_path(opts.game_dir, &f.path)
                .ok()
                .map(|dest| crate::download::partial_path(&dest))
        }));
    drop(opts.total_hold);

    // 4. Sort missing large files largest-first (LPT) to avoid single-file tail latency.
    missing_large.sort_by_key(|a| std::cmp::Reverse(a.size));

    let total_transfer_files = missing_large.len() + usize::from(use_small_bundle);
    if !use_small_bundle && !missing_large.is_empty() {
        let mut first_external: Option<String> = None;
        let mut any_primary = false;
        for entry in &missing_large {
            if let Some((source_name, _)) = candidate_urls_for_file(entry, &mirrors, &base_dir)
                .into_iter()
                .next()
            {
                if source_name == primary_mirror {
                    any_primary = true;
                    break;
                }
                if first_external.is_none() {
                    first_external = Some(source_name);
                }
            }
        }
        if !any_primary {
            if let Some(source_name) = first_external {
                (opts.on_mirror)(source_name, None);
            }
        }
    }
    if total_transfer_files > 0 {
        (opts.on_status)(
            "modpack",
            tr!(
                "Загрузка файлов пака",
                "Завантаження файлів пака",
                "Downloading pack files"
            ),
            true,
        );
    }

    // 5. Run small-bundle extraction and large/individual file downloads concurrently!
    // If the small bundle fails with a non-cancellation error (e.g. 404 on every mirror),
    // fall back gracefully to downloading any still-missing small files individually.
    let bundle_progress = progress.clone();
    let bundle_fut = async {
        if !use_small_bundle {
            return Ok::<_, String>((Vec::<(String, LocalFileEntry)>::new(), 0u64, false));
        }
        let bundle = manifest.small_bundle.as_ref().unwrap();
        let was_cached = bundle_cached_path.is_some();
        match fetch_and_extract_small_bundle(
            opts.downloader,
            opts.game_dir,
            &cas_root,
            bundle,
            bundle_cached_path,
            &missing_small,
            &mirrors,
            &base_dir,
            &bundle_progress,
            has_network_bytes,
        )
        .await
        {
            Ok(extracted) => Ok((extracted, if was_cached { 0 } else { bundle.size }, false)),
            Err(err) => {
                if opts.downloader.cancel_flag.load(Ordering::SeqCst) {
                    return Err("Download cancelled".to_string());
                }
                log::warn!(
                    "[pack-sync] small-files bundle unavailable ({err}); falling back to individual downloads"
                );
                opts.downloader
                    .add_grand_total(missing_small.iter().map(|f| f.size).sum());
                opts.downloader
                    .abandon_planned(&small_bundle_partial(opts.game_dir), bundle_wire_bytes);
                Ok((Vec::new(), 0u64, true))
            }
        }
    };

    let completed_counter = Arc::new(AtomicUsize::new(0));
    let large_progress = progress.clone();
    let large_fut = async {
        let mut results = Vec::with_capacity(missing_large.len());
        let mut bytes_dl = 0u64;
        let mut bytes_delta_saved = 0u64;
        let mut delta_count = 0usize;

        type LargeSyncOutcome = (String, LocalFileEntry, u64, u64, bool);
        let stream_results: Vec<Result<LargeSyncOutcome, String>> =
            futures_util::stream::iter(missing_large)
                .map(|entry| {
                    let plan = delta_plans.get(&entry.sha256).cloned();
                    let mirrors = mirrors.clone();
                    let base_dir = base_dir.clone();
                    let cas_root = cas_root.clone();
                    let game_dir = opts.game_dir.to_path_buf();
                    let completed_counter = completed_counter.clone();
                    let progress = large_progress.clone();
                    async move {
                        let idx = completed_counter.fetch_add(1, Ordering::Relaxed) + 1;
                        let (local_entry, dl_bytes, saved_bytes, used_delta) = sync_single_file(
                            opts.downloader,
                            &game_dir,
                            &cas_root,
                            &entry,
                            plan.as_ref(),
                            &mirrors,
                            &base_dir,
                            idx,
                            total_transfer_files,
                            &progress,
                            has_network_bytes,
                        )
                        .await?;
                        Ok((entry.path, local_entry, dl_bytes, saved_bytes, used_delta))
                    }
                })
                .buffer_unordered(12)
                .collect()
                .await;

        for res in stream_results {
            let (path, entry, dl, saved, used_delta) = res?;
            bytes_dl += dl;
            bytes_delta_saved += saved;
            if used_delta {
                delta_count += 1;
            }
            results.push((path, entry));
        }
        Ok::<_, String>((results, bytes_dl, bytes_delta_saved, delta_count))
    };

    // Await both branches to quiesce before returning on error so the blocking bundle
    // extractor never outlives sync_pack or overlaps a subsequent retry.
    let (bundle_res, large_res) = tokio::join!(
        async {
            let res = bundle_fut.await;
            if res.is_err() {
                opts.downloader.cancel();
            }
            res
        },
        async {
            let probe = async {
                probe_unknown_sizes(
                    opts.downloader,
                    opts.game_dir,
                    &unsized_files,
                    &mirrors,
                    &base_dir,
                )
                .await;
                std::future::pending::<()>().await;
            };
            let res = tokio::select! {
                res = large_fut => res,
                () = probe => unreachable!("the probe never resolves"),
            };
            if res.is_err() {
                opts.downloader.cancel();
            }
            res
        },
    );
    let (bundle_entries, bundle_bytes, bundle_fell_back) = bundle_res?;
    let (large_entries, large_bytes, delta_saved, delta_count) = large_res?;

    if use_small_bundle && !bundle_fell_back {
        report.used_small_bundle = true;
        report.downloaded_files += bundle_entries.len();
        report.bytes_downloaded += bundle_bytes;
        for (path, entry) in bundle_entries {
            newly_written_paths.insert(path.clone());
            new_state_files.insert(path, entry);
        }
    }
    report.downloaded_files += large_entries.len();
    report.bytes_downloaded += large_bytes;
    report.bytes_saved_by_delta = delta_saved;
    report.delta_files = delta_count;
    for (path, entry) in large_entries {
        newly_written_paths.insert(path.clone());
        new_state_files.insert(path, entry);
    }

    if bundle_fell_back {
        let fallback_small: Vec<PackManifestFile> = missing_small
            .into_iter()
            .filter(|f| !new_state_files.contains_key(&f.path))
            .collect();
        if !fallback_small.is_empty() {
            let fallback_total = fallback_small.len();
            let fb_counter = Arc::new(AtomicUsize::new(0));
            let fb_results: Vec<Result<(String, LocalFileEntry, u64), String>> =
                futures_util::stream::iter(fallback_small)
                    .map(|entry| {
                        let mirrors = mirrors.clone();
                        let base_dir = base_dir.clone();
                        let cas_root = cas_root.clone();
                        let game_dir = opts.game_dir.to_path_buf();
                        let fb_counter = fb_counter.clone();
                        let progress = progress.clone();
                        async move {
                            let idx = fb_counter.fetch_add(1, Ordering::Relaxed) + 1;
                            let (local_entry, dl_bytes, _, _) = sync_single_file(
                                opts.downloader,
                                &game_dir,
                                &cas_root,
                                &entry,
                                None,
                                &mirrors,
                                &base_dir,
                                idx,
                                fallback_total,
                                &progress,
                                true,
                            )
                            .await?;
                            Ok((entry.path, local_entry, dl_bytes))
                        }
                    })
                    .buffer_unordered(12)
                    .collect()
                    .await;
            for res in fb_results {
                let (path, entry, dl) = res?;
                report.downloaded_files += 1;
                report.bytes_downloaded += dl;
                newly_written_paths.insert(path.clone());
                new_state_files.insert(path, entry);
            }
        }
    }

    if opts.downloader.cancel_flag.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }

    let apply_has_net = has_network_bytes || report.bytes_downloaded > 0;
    let emit_apply = |item: &str, done: usize| {
        if !apply_has_net || opts.downloader.is_network_done() {
            progress.emit_now(SyncStage::Apply, item, done, 100, apply_has_net);
        }
    };
    emit_apply(
        tr!(
            "Очистка устаревших файлов",
            "Очищення застарілих файлів",
            "Removing outdated files"
        ),
        75,
    );

    // 6. Prune obsolete files from previous state (including any pending removals or legacy packwiz.json).
    let active_paths: HashSet<String> = new_state_files.keys().cloned().collect();
    let mut old_entries: Vec<(String, bool)> = prev_state
        .as_ref()
        .map(|s| {
            s.files
                .iter()
                .map(|(k, v)| (k.clone(), v.preserve))
                .chain(s.pending_removals.iter().map(|p| (p.clone(), false)))
                .collect()
        })
        .unwrap_or_default();
    let migrated_legacy = prev_state.is_none() && opts.game_dir.join(LEGACY_PACKWIZ_JSON).is_file();
    if migrated_legacy {
        old_entries.extend(
            legacy_packwiz_paths(opts.game_dir)
                .into_iter()
                .map(|p| (p, false)),
        );
    }
    let mut pending_removals: Vec<String> = Vec::new();
    let mut seen_old: HashSet<String> = HashSet::new();
    for (old, was_preserved) in old_entries {
        if !seen_old.insert(old.clone()) || active_paths.contains(&old) || !valid_relative(&old) {
            continue;
        }
        if was_preserved || installed_files::is_game_mutable(&old) {
            continue;
        }
        let Ok(target) = safe_pack_path(opts.game_dir, &old) else {
            continue;
        };
        if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
            if fs::remove_file(&target).is_ok() {
                report.pruned_files += 1;
                // Clean up empty parent directories under game_dir.
                let mut cur = target.parent();
                while let Some(dir) = cur {
                    if dir == opts.game_dir || !dir.starts_with(opts.game_dir) {
                        break;
                    }
                    if fs::remove_dir(dir).is_err() {
                        break;
                    }
                    cur = dir.parent();
                }
            } else if target.exists() {
                pending_removals.push(old);
            }
        }
    }

    // 7. Persist unified state FIRST (before deleting legacy packwiz.json), then clean up
    // legacy artifacts, record launcher-owned files in installed-files.json, and run CAS GC.
    emit_apply(
        tr!(
            "Сохранение состояния сборки",
            "Збереження стану збірки",
            "Saving build state"
        ),
        84,
    );
    let final_state = PackLocalState {
        schema: 1,
        version: manifest.version.clone(),
        index_hash: manifest.index_hash.clone(),
        files: new_state_files.clone(),
        pending_removals: pending_removals.clone(),
    };
    save_local_state(opts.game_dir, &final_state)?;

    if !pending_removals.is_empty() {
        let removed_list = pending_removals.join(", ");
        return Err(tr!(
            format!(
                "Не удалось удалить устаревшие файлы пака ({removed_list}): закрой игру и повтори обновление."
            ),
            format!(
                "Не вдалося видалити застарілі файли пака ({removed_list}): закрий гру й повтори оновлення."
            ),
            format!(
                "Couldn't remove outdated pack files ({removed_list}): close the game and retry the update."
            )
        ));
    }

    // Remove legacy packwiz artifacts only AFTER the replacement native state is committed.
    for obsolete in [
        LEGACY_PACKWIZ_JSON,
        LEGACY_INSTALLER_JAR,
        LEGACY_BOOTSTRAP_JAR,
    ] {
        let p = opts.game_dir.join(obsolete);
        if p.is_file() {
            let _ = fs::remove_file(p);
        }
    }
    let legacy_cache = opts.app_data_dir.join(LEGACY_HASH_CACHE);
    if legacy_cache.is_file() {
        let _ = fs::remove_file(legacy_cache);
    }

    emit_apply(
        tr!(
            "Обновление индекса файлов",
            "Оновлення індексу файлів",
            "Updating the file index"
        ),
        90,
    );
    let mut newly_written_pairs = Vec::new();
    let mut existing_matched_pairs = Vec::new();
    for (rel, entry) in &new_state_files {
        if entry.sha256.is_empty() {
            continue;
        }
        if newly_written_paths.contains(rel) {
            newly_written_pairs.push((rel.clone(), entry.sha256.clone()));
        } else {
            existing_matched_pairs.push((rel.clone(), entry.sha256.clone()));
        }
    }
    installed_files::record_prehashed_files(
        opts.game_dir,
        newly_written_pairs,
        existing_matched_pairs,
    );

    // Run CAS LRU GC in background-safe blocking task so unreferenced objects stay <= 2 GiB.
    emit_apply(
        tr!("Очистка кеша", "Очищення кешу", "Clearing the cache"),
        95,
    );
    let mut referenced: HashSet<String> = final_state
        .files
        .values()
        .filter(|e| !e.sha256.is_empty())
        .map(|e| e.sha256.to_ascii_lowercase())
        .collect();
    if let Some(bundle) = &manifest.small_bundle {
        referenced.insert(bundle.sha256.to_ascii_lowercase());
    }
    let cas_gc_root = cas_root.clone();
    let _ = tokio::task::spawn_blocking(move || {
        cas::gc_unreferenced(&cas_gc_root, &referenced, cas::DEFAULT_MAX_ORPHAN_BYTES)
    })
    .await;

    Ok(report)
}

fn small_bundle_partial(game_dir: &Path) -> PathBuf {
    game_dir.join(".blockfield-small-bundle.tar.gz.part")
}

/// Ask the sources for file sizes a legacy manifest does not state, so the total is
/// known within the first seconds instead of when the last file starts.
async fn probe_unknown_sizes(
    downloader: &Downloader,
    game_dir: &Path,
    files: &[PackManifestFile],
    mirrors: &[ResolvedMirror],
    base_dir: &str,
) {
    let probes = futures_util::stream::iter(files).for_each_concurrent(12, |entry| async move {
        let Ok(dest) = safe_pack_path(game_dir, &entry.path) else {
            return;
        };
        let Some((_, url)) = candidate_urls_for_file(entry, mirrors, base_dir)
            .into_iter()
            .next()
        else {
            return;
        };
        let Ok(response) = Downloader::fast_http_client().head(url).send().await else {
            return;
        };
        let size = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|&size| size > 0);
        if let Some(size) = size.filter(|_| response.status().is_success()) {
            downloader.announce_size(&crate::download::partial_path(&dest), size);
        }
    });
    let _ = tokio::time::timeout(SIZE_PROBE_BUDGET, probes).await;
}

#[allow(clippy::too_many_arguments)]
async fn fetch_and_extract_small_bundle(
    downloader: &Downloader,
    game_dir: &Path,
    cas_root: &Path,
    bundle: &SmallBundleMeta,
    cached_bundle_path: Option<PathBuf>,
    needed_files: &[PackManifestFile],
    mirrors: &[ResolvedMirror],
    base_dir: &str,
    progress: &Arc<LocalProgressThrottle>,
    has_network_bytes: bool,
) -> Result<Vec<(String, LocalFileEntry)>, String> {
    if bundle.format != "tar.gz" {
        return Err(format!("Unsupported smallBundle format: {}", bundle.format));
    }
    // Reuse pre-verified CAS bundle if available; otherwise download and store in CAS.
    let bundle_path = if let Some(cached) = cached_bundle_path {
        cached
    } else {
        let partial = small_bundle_partial(game_dir);
        let sources = candidate_urls_for_small_bundle(bundle, mirrors, base_dir);
        if sources.is_empty() {
            return Err("No download sources for small-files.tar.gz".to_string());
        }
        let mut last_err = String::new();
        let mut ok_sha = None;
        for (idx, (source_name, url)) in sources.iter().enumerate() {
            let fast = idx + 1 < sources.len();
            match downloader
                .download_partial_resumable_from_source(
                    url,
                    &partial,
                    "small-files.tar.gz",
                    bundle.size,
                    1,
                    1,
                    true,
                    false,
                    fast,
                    Some(source_name.as_str()),
                )
                .await
            {
                Ok(digests) => {
                    let sha = match digests.sha256 {
                        Some(h) => h,
                        None => Downloader::sha256_file(&partial)
                            .map_err(|e| format!("small-files hash error: {e}"))?,
                    };
                    if sha.eq_ignore_ascii_case(&bundle.sha256) {
                        ok_sha = Some(sha);
                        break;
                    }
                    let _ = fs::remove_file(&partial);
                    last_err = format!(
                        "small-files.tar.gz SHA-256 mismatch (expected {}, got {sha})",
                        bundle.sha256
                    );
                }
                Err(err) => {
                    last_err = err.to_string();
                    if downloader.cancel_flag.load(Ordering::SeqCst) {
                        return Err("Download cancelled".to_string());
                    }
                }
            }
        }
        let sha = ok_sha.ok_or_else(|| format!("small-files.tar.gz failed: {last_err}"))?;
        cas::put_from_partial(cas_root, &partial, &sha)
            .map_err(|e| format!("Failed to store small-files bundle in CAS: {e}"))?
    };

    // Extract only the needed entries on a blocking worker thread.
    let game_dir_owned = game_dir.to_path_buf();
    let cas_root_owned = cas_root.to_path_buf();
    let cancel_flag = downloader.cancel_flag.clone();
    let emit_extract_progress = !has_network_bytes || downloader.is_network_done();
    let extract_progress = progress.clone();
    let needed_map: HashMap<String, PackManifestFile> = needed_files
        .iter()
        .map(|f| (f.path.clone(), f.clone()))
        .collect();

    tokio::task::spawn_blocking(move || -> Result<Vec<(String, LocalFileEntry)>, String> {
        let file = fs::File::open(&bundle_path)
            .map_err(|e| format!("Failed to open small-files bundle: {e}"))?;
        let gz = flate2::read::GzDecoder::new(BufReader::with_capacity(128 * 1024, file));
        let mut archive = tar::Archive::new(gz);
        let entries = archive
            .entries()
            .map_err(|e| format!("Failed to read small-files tar: {e}"))?;

        let needed_total = needed_map.len().max(1);
        let mut results = Vec::with_capacity(needed_map.len());
        let mut pending: HashSet<String> = needed_map.keys().cloned().collect();
        let mut total_extracted = 0u64;
        let mut created_dirs: HashSet<PathBuf> = HashSet::new();
        static BUNDLE_STAGE_SEQ: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);

        for entry in entries {
            if cancel_flag.load(Ordering::SeqCst) {
                return Err("Download cancelled".to_string());
            }
            let mut entry = entry.map_err(|e| format!("Bundle entry error: {e}"))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .map_err(|e| format!("Bundle entry path error: {e}"))?
                .to_string_lossy()
                .replace('\\', "/");
            if !valid_relative(&rel) {
                return Err(format!("Unsafe path in small-files bundle: {rel}"));
            }
            let Some(spec) = needed_map.get(&rel) else {
                continue;
            };
            if !pending.contains(&rel) {
                // Ignore duplicate tar members so a repeated path cannot satisfy another missing file.
                continue;
            }
            let dest = safe_pack_path(&game_dir_owned, &rel)?;
            if spec.preserve && dest.is_file() {
                if let Some((mtime_ns, size)) = file_stat_basic(&dest) {
                    pending.remove(&rel);
                    results.push((
                        rel,
                        LocalFileEntry {
                            size,
                            mtime_ns,
                            sha256: spec.sha256.clone(),
                            preserve: true,
                        },
                    ));
                }
                continue;
            }
            let expected_size = entry
                .header()
                .size()
                .map_err(|e| format!("Bundle entry size error: {e}"))?;
            total_extracted = total_extracted.saturating_add(expected_size);
            if total_extracted > MAX_SMALL_BUNDLE_UNCOMPRESSED {
                return Err("small-files bundle exceeds safe uncompressed limit".to_string());
            }
            if let Some(parent) = dest.parent() {
                if created_dirs.insert(parent.to_path_buf()) {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
                }
            }
            let seq = BUNDLE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let mut stage_name = dest.as_os_str().to_os_string();
            stage_name.push(format!(".bundle-{}-{seq}.part", std::process::id()));
            let partial = PathBuf::from(stage_name);
            let out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&partial)
                .map_err(|e| format!("Failed to create {}: {e}", partial.display()))?;
            let mut writer = BufWriter::with_capacity(64 * 1024, out);
            let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
            let mut buf = [0u8; 64 * 1024];
            let mut copied = 0u64;
            loop {
                let n = entry
                    .read(&mut buf)
                    .map_err(|e| format!("Bundle read failed for {rel}: {e}"))?;
                if n == 0 {
                    break;
                }
                use sha2::Digest;
                hasher.update(&buf[..n]);
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| format!("Bundle write failed for {rel}: {e}"))?;
                copied += n as u64;
            }
            writer
                .flush()
                .map_err(|e| format!("Bundle flush failed for {rel}: {e}"))?;
            drop(writer);
            use sha2::Digest;
            let actual_sha = crate::download::hex_digest(&hasher.finalize());
            if !spec.sha256.is_empty() && !actual_sha.eq_ignore_ascii_case(&spec.sha256) {
                let _ = fs::remove_file(&partial);
                return Err(format!(
                    "Bundle entry {rel} SHA-256 mismatch (expected {}, got {actual_sha})",
                    spec.sha256
                ));
            }
            if spec.size > 0 && copied != spec.size {
                let _ = fs::remove_file(&partial);
                return Err(format!(
                    "Bundle entry {rel} size mismatch (expected {}, got {copied})",
                    spec.size
                ));
            }
            // Store into CAS and materialize (hardlink immutable, copy mutable).
            let mutable = is_mutable_file(&rel, spec.preserve);
            if cas::put_from_partial(&cas_root_owned, &partial, &actual_sha).is_ok() {
                let ok = if mutable {
                    cas::materialize_mutable(&cas_root_owned, &actual_sha, &dest)
                } else {
                    cas::materialize_immutable(&cas_root_owned, &actual_sha, &dest)
                };
                if !matches!(ok, Ok(true)) {
                    return Err(format!("Failed to materialize {rel} from CAS"));
                }
            } else {
                crate::download::activate_partial_with_sha256(&partial, &dest, Some(&actual_sha))
                    .map_err(|e| format!("Failed to activate {rel}: {e}"))?;
            }
            let (mtime_ns, size) = file_stat_basic(&dest)
                .ok_or_else(|| format!("Extracted file missing after activation: {rel}"))?;
            pending.remove(&rel);
            let done_count = results.len() + 1;
            if emit_extract_progress {
                extract_progress.emit_throttled(
                    SyncStage::Apply,
                    &rel,
                    70 * done_count / needed_total,
                    100,
                    has_network_bytes,
                    done_count == 1 || done_count == needed_total,
                );
            }
            results.push((
                rel,
                LocalFileEntry {
                    size,
                    mtime_ns,
                    sha256: actual_sha,
                    preserve: spec.preserve,
                },
            ));
        }

        if !pending.is_empty() {
            return Err(format!(
                "small-files bundle missing {} expected entries",
                pending.len()
            ));
        }
        Ok(results)
    })
    .await
    .map_err(|e| format!("Bundle extraction task failed: {e}"))?
}

#[allow(clippy::too_many_arguments)]
async fn sync_single_file(
    downloader: &Downloader,
    game_dir: &Path,
    cas_root: &Path,
    entry: &PackManifestFile,
    delta_plan: Option<&crate::chunk_delta::DeltaPlan>,
    mirrors: &[ResolvedMirror],
    base_dir: &str,
    file_index: usize,
    file_count: usize,
    progress: &Arc<LocalProgressThrottle>,
    has_network_bytes: bool,
) -> Result<(LocalFileEntry, u64, u64, bool), String> {
    let dest = safe_pack_path(game_dir, &entry.path)?;
    let partial = crate::download::partial_path(&dest);
    let sources = candidate_urls_for_file(entry, mirrors, base_dir);
    if sources.is_empty() {
        return Err(format!("No download sources for {}", entry.path));
    }

    // Fast path 1: Range-delta assembly against local old JAR (<= 10 single-range requests).
    if let Some(plan) = delta_plan {
        if let Some((sha256, bytes_dl)) = try_delta_download(
            downloader,
            entry,
            plan,
            &sources,
            &partial,
            progress,
            has_network_bytes,
        )
        .await?
        {
            return finish_synced_file(
                cas_root,
                &partial,
                &dest,
                entry,
                &sha256,
                bytes_dl,
                plan.bytes_reused,
                true,
            );
        }
        downloader.replace_ranges_with_full(&partial, &entry.path, &plan.fetch_ranges, entry.size);
    }

    // Fast path 2: Full download (4 parallel single-range streams for files >= 16 MiB).
    let want_sha512 = entry.hash_format == "sha512";
    let mut last_error = String::new();
    for (idx, (source_name, url)) in sources.iter().enumerate() {
        if downloader.cancel_flag.load(Ordering::SeqCst) {
            return Err("Download cancelled".to_string());
        }
        let fast = idx + 1 < sources.len() && entry.size < PARALLEL_RANGE_MIN_BYTES;
        let dl_result = if entry.size >= PARALLEL_RANGE_MIN_BYTES && idx == 0 {
            downloader
                .download_ranged_parallel_from_source(
                    url,
                    &partial,
                    &entry.path,
                    entry.size,
                    PARALLEL_RANGE_STREAMS,
                    file_index,
                    file_count,
                    true,
                    want_sha512,
                    Some(source_name.as_str()),
                )
                .await
        } else {
            downloader
                .download_partial_resumable_from_source(
                    url,
                    &partial,
                    &entry.path,
                    entry.size,
                    file_index,
                    file_count,
                    true,
                    want_sha512,
                    fast,
                    Some(source_name.as_str()),
                )
                .await
        };
        match dl_result {
            Ok(digests) => {
                let sha256 = match digests.sha256 {
                    Some(h) => h,
                    None => Downloader::sha256_file(&partial)
                        .map_err(|e| format!("SHA-256 error for {}: {e}", entry.path))?,
                };
                if verify_file_digest(&partial, entry, &sha256, digests.sha512.as_deref()) {
                    let bytes = entry
                        .size
                        .max(fs::metadata(&partial).map(|m| m.len()).unwrap_or(0));
                    return finish_synced_file(
                        cas_root, &partial, &dest, entry, &sha256, bytes, 0, false,
                    );
                }
                let _ = fs::remove_file(&partial);
                last_error = format!("Checksum mismatch for {} from {url}", entry.path);
            }
            Err(err) => {
                if downloader.cancel_flag.load(Ordering::SeqCst) {
                    return Err("Download cancelled".to_string());
                }
                log::warn!("[pack-sync] {} from {url} failed: {err}", entry.path);
                last_error = err.to_string();
            }
        }
    }
    Err(format!("Failed to download {}: {last_error}", entry.path))
}

async fn try_delta_download(
    downloader: &Downloader,
    entry: &PackManifestFile,
    plan: &crate::chunk_delta::DeltaPlan,
    sources: &[(String, String)],
    partial: &Path,
    progress: &Arc<LocalProgressThrottle>,
    has_network_bytes: bool,
) -> Result<Option<(String, u64)>, String> {
    for (src_idx, (source_name, url)) in sources.iter().enumerate() {
        if downloader.cancel_flag.load(Ordering::SeqCst) {
            return Err("Download cancelled".to_string());
        }
        let fast = src_idx + 1 < sources.len();
        let fetched_res: Vec<Result<(usize, Vec<u8>), crate::download::DownloadError>> =
            futures_util::stream::iter(plan.fetch_ranges.iter().copied().enumerate())
                .map(|(r_idx, (start, end))| {
                    let url = url.clone();
                    let label = entry.path.clone();
                    let source_name = source_name.clone();
                    async move {
                        let bytes = downloader
                            .fetch_single_range_from_source(
                                &url,
                                start,
                                end,
                                &label,
                                fast,
                                Some(source_name.as_str()),
                            )
                            .await?;
                        Ok((r_idx, bytes))
                    }
                })
                .buffer_unordered(PARALLEL_RANGE_STREAMS)
                .collect()
                .await;

        let mut fetched = vec![Vec::new(); plan.fetch_ranges.len()];
        let mut range_ok = true;
        for item in fetched_res {
            match item {
                Ok((r_idx, bytes)) => fetched[r_idx] = bytes,
                Err(err) => {
                    if downloader.cancel_flag.load(Ordering::SeqCst) {
                        return Err("Download cancelled".to_string());
                    }
                    log::warn!(
                        "[pack-sync] delta range fetch failed for {} on {url}: {err}",
                        entry.path
                    );
                    range_ok = false;
                    break;
                }
            }
        }
        if !range_ok {
            continue;
        }
        if !has_network_bytes || downloader.is_network_done() {
            progress.emit_now(SyncStage::Apply, &entry.path, 50, 100, has_network_bytes);
        }
        let plan_owned = plan.clone();
        let partial_owned = partial.to_path_buf();
        let assembled = tokio::task::spawn_blocking(move || {
            assemble_file(&plan_owned, &fetched, &partial_owned)
        })
        .await
        .map_err(|e| format!("Delta assembly task failed: {e}"))?;
        match assembled {
            Ok((sha256, sha512)) => {
                if verify_file_digest(partial, entry, &sha256, Some(&sha512)) {
                    log::info!(
                        "[pack-sync] delta assembled {} (fetched {} B, reused {} B in {} ranges)",
                        entry.path,
                        plan.bytes_to_fetch,
                        plan.bytes_reused,
                        plan.fetch_ranges.len()
                    );
                    return Ok(Some((sha256, plan.bytes_to_fetch)));
                }
                let _ = fs::remove_file(partial);
                log::warn!(
                    "[pack-sync] delta checksum mismatch for {}, falling back to full download",
                    entry.path
                );
                return Ok(None);
            }
            Err(err) => {
                let _ = fs::remove_file(partial);
                log::warn!(
                    "[pack-sync] delta assembly failed for {}, falling back: {err}",
                    entry.path
                );
                return Ok(None);
            }
        }
    }
    Ok(None)
}

fn verify_file_digest(
    path: &Path,
    entry: &PackManifestFile,
    sha256: &str,
    sha512: Option<&str>,
) -> bool {
    if !entry.sha256.is_empty() && !sha256.eq_ignore_ascii_case(&entry.sha256) {
        return false;
    }
    match entry.hash_format.as_str() {
        "sha256" => sha256.eq_ignore_ascii_case(&entry.hash),
        "sha512" => match sha512 {
            Some(actual) => actual.eq_ignore_ascii_case(&entry.hash),
            None => Downloader::sha512_file(path)
                .is_ok_and(|actual| actual.eq_ignore_ascii_case(&entry.hash)),
        },
        "sha1" => {
            Downloader::sha1_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(&entry.hash))
        }
        "md5" => {
            Downloader::md5_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(&entry.hash))
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_synced_file(
    cas_root: &Path,
    partial: &Path,
    dest: &Path,
    entry: &PackManifestFile,
    sha256: &str,
    bytes_dl: u64,
    bytes_saved: u64,
    used_delta: bool,
) -> Result<(LocalFileEntry, u64, u64, bool), String> {
    let mutable = is_mutable_file(&entry.path, entry.preserve);
    if cas::put_from_partial(cas_root, partial, sha256).is_ok() {
        let mat = if mutable {
            cas::materialize_mutable(cas_root, sha256, dest)
        } else {
            cas::materialize_immutable(cas_root, sha256, dest)
        };
        if !matches!(mat, Ok(true)) {
            return Err(format!("Failed to materialize {} from CAS", entry.path));
        }
    } else {
        crate::download::activate_partial_with_sha256(partial, dest, Some(sha256))
            .map_err(|e| format!("Failed to activate {}: {e}", entry.path))?;
    }
    let (mtime_ns, size) = file_stat_basic(dest)
        .ok_or_else(|| format!("Synced file missing after activation: {}", entry.path))?;
    Ok((
        LocalFileEntry {
            size,
            mtime_ns,
            sha256: sha256.to_string(),
            preserve: entry.preserve,
        },
        bytes_dl,
        bytes_saved,
        used_delta,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::noop_guard_sink;
    use sha2::Digest;
    use std::collections::HashMap as StdHashMap;
    use std::net::TcpListener;

    fn start_test_http_server(
        routes: StdHashMap<String, Vec<u8>>,
    ) -> (String, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let handle = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(false);
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or_default();
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                if path == "/__shutdown" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    break;
                }
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let range_hdr = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string());
                match routes.get(path) {
                    Some(body) => {
                        if let Some(range) =
                            range_hdr.and_then(|r| r.strip_prefix("bytes=").map(str::to_string))
                        {
                            let (s_str, e_str) = range.split_once('-').unwrap_or(("0", ""));
                            let start: usize = s_str.parse().unwrap_or(0);
                            let end: usize = if e_str.is_empty() {
                                body.len().saturating_sub(1)
                            } else {
                                e_str.parse().unwrap_or(body.len().saturating_sub(1))
                            }
                            .min(body.len().saturating_sub(1));
                            let slice = &body[start..=end];
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                                slice.len(),
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(slice);
                        } else {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(body);
                        }
                    }
                    None => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    fn make_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            for (name, bytes) in entries {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(bytes.len() as u64);
                hdr.set_mode(0o644);
                hdr.set_cksum();
                builder.append_data(&mut hdr, *name, *bytes).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar_buf).unwrap();
        gz.finish().unwrap()
    }

    fn make_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zf = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, bytes) in entries {
                zf.start_file(*name, opts).unwrap();
                zf.write_all(bytes).unwrap();
            }
            zf.finish().unwrap();
        }
        buf.into_inner()
    }

    #[tokio::test]
    async fn sync_uses_small_bundle_cas_and_range_delta_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let game_dir = tmp.path().join("BlockField");
        let ws_dir = tmp.path().join("BlockField-Workshop");
        let app_data = tmp.path().join("app-data");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&ws_dir).unwrap();

        // Build 12 small files so SMALL_BUNDLE_THRESHOLD (10) triggers.
        let mut small_entries: Vec<(String, Vec<u8>)> = (0..12)
            .map(|i| {
                (
                    format!("tacz/gun_{i}.json"),
                    format!("{{\"id\":{i}}}").into_bytes(),
                )
            })
            .collect();
        small_entries.push(("config/user.toml".into(), b"default = true\n".to_vec()));
        let bundle_refs: Vec<(&str, &[u8])> = small_entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect();
        let bundle_bytes = make_tar_gz(&bundle_refs);
        let bundle_sha = crate::download::hex_digest(&sha2::Sha256::digest(&bundle_bytes));

        // Build two versions of a large mod JAR with a shared 48 KiB incompressible asset.
        let mut state = 0xfeed_face_cafe_babeu64;
        let shared_asset: Vec<u8> = (0..48 * 1024)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 33) as u8
            })
            .collect();
        let jar_v1 = make_jar(&[
            ("assets/bf/tex.png", &shared_asset),
            ("com/bf/Main.class", b"v1"),
        ]);
        let jar_v2 = make_jar(&[
            ("assets/bf/tex.png", &shared_asset),
            ("com/bf/Main.class", b"v2-updated"),
        ]);
        let v1_sha256 = crate::download::hex_digest(&sha2::Sha256::digest(&jar_v1));
        let v1_sha512 = crate::download::hex_digest(&sha2::Sha512::digest(&jar_v1));
        let v2_sha256 = crate::download::hex_digest(&sha2::Sha256::digest(&jar_v2));
        let v2_sha512 = crate::download::hex_digest(&sha2::Sha512::digest(&jar_v2));

        // Encode pack-chunks.bin for jar_v2.
        let v2_chunks = crate::chunk_delta::chunk_file_bytes(&jar_v2);
        let mut chunks_bin = Vec::new();
        chunks_bin.extend_from_slice(crate::chunk_delta::CHUNK_INDEX_MAGIC);
        chunks_bin.extend_from_slice(&crate::chunk_delta::CHUNK_INDEX_VERSION.to_le_bytes());
        chunks_bin.extend_from_slice(&1u16.to_le_bytes());
        chunks_bin.extend_from_slice(&sha2::Sha256::digest(&jar_v2));
        chunks_bin.extend_from_slice(&(jar_v2.len() as u64).to_le_bytes());
        chunks_bin.extend_from_slice(&(v2_chunks.len() as u32).to_le_bytes());
        for (_, rec) in &v2_chunks {
            chunks_bin.extend_from_slice(&rec.len.to_le_bytes());
            chunks_bin.extend_from_slice(&rec.hash16);
        }
        let chunks_sha = crate::download::hex_digest(&sha2::Sha256::digest(&chunks_bin));

        let build_manifest = |ver: &str,
                              idx: &str,
                              mod_name: &str,
                              mod_bytes: &[u8],
                              sha256: &str,
                              sha512: &str,
                              with_chunks: bool| {
            let mut files = Vec::new();
            for (path, bytes) in &small_entries {
                let s = crate::download::hex_digest(&sha2::Sha256::digest(bytes));
                files.push(serde_json::json!({
                    "path": path,
                    "size": bytes.len(),
                    "sha256": s,
                    "r2Key": s,
                    "hashFormat": "sha256",
                    "hash": s,
                    "fallbackPath": path,
                    "side": "both",
                    "preserve": path == "config/user.toml",
                    "inSmallBundle": true,
                    "chunked": false
                }));
            }
            files.push(serde_json::json!({
                "path": mod_name,
                "size": mod_bytes.len(),
                "sha256": sha256,
                "r2Key": sha512,
                "hashFormat": "sha512",
                "hash": sha512,
                "fallbackPath": format!("files/{mod_name}"),
                "side": "client",
                "preserve": false,
                "inSmallBundle": false,
                "chunked": with_chunks
            }));
            serde_json::to_vec(&serde_json::json!({
                "schema": 1,
                "version": ver,
                "indexHash": idx,
                "minecraft": "1.21.1",
                "loader": "0.19.3",
                "smallBundle": {
                    "format": "tar.gz",
                    "sha256": bundle_sha,
                    "size": bundle_bytes.len(),
                    "r2Key": bundle_sha,
                    "fallbackPath": "small-files.tar.gz",
                    "fileCount": small_entries.len()
                },
                "chunkIndex": with_chunks.then(|| serde_json::json!({
                    "path": "pack-chunks.bin",
                    "sha256": chunks_sha,
                    "size": chunks_bin.len()
                })),
                "files": files
            }))
            .unwrap()
        };

        let mut routes = StdHashMap::new();
        routes.insert(
            "/v1/pack-manifest.json".to_string(),
            build_manifest(
                "2.85.1",
                "idx-v1",
                "mods/blockfield-client-2.85.1.jar",
                &jar_v1,
                &v1_sha256,
                &v1_sha512,
                false,
            ),
        );
        routes.insert(
            "/v2/pack-manifest.json".to_string(),
            build_manifest(
                "2.85.2",
                "idx-v2",
                "mods/blockfield-client-2.85.2.jar",
                &jar_v2,
                &v2_sha256,
                &v2_sha512,
                true,
            ),
        );
        routes.insert("/v2/pack-chunks.bin".to_string(), chunks_bin.clone());
        routes.insert(format!("/r2/{bundle_sha}"), bundle_bytes.clone());
        routes.insert(format!("/r2/{v1_sha512}"), jar_v1.clone());
        routes.insert(format!("/r2/{v2_sha512}"), jar_v2.clone());

        let (base_url, hits, server_handle) = start_test_http_server(routes);
        let mirrors_json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "mirrors": [{"name": "Local R2", "url": format!("{base_url}/r2/{{hash}}")}]
        }))
        .unwrap();
        // Actually mirror URL needs base_url after bind; test fallback path works too, OR re-bind?
        // Even better: test server without mirrors.json serves fallbackPath, so add fallback routes!
        let _ = mirrors_json;
        let _ = reqwest::get(format!("{base_url}/__shutdown")).await;
        server_handle.join().unwrap();

        // Now build server with mirrors.json knowing its own bound URL (use fallback routes).
        let mut routes2 = StdHashMap::new();
        routes2.insert(
            "/v1/pack-manifest.json".to_string(),
            build_manifest(
                "2.85.1",
                "idx-v1",
                "mods/blockfield-client-2.85.1.jar",
                &jar_v1,
                &v1_sha256,
                &v1_sha512,
                false,
            ),
        );
        routes2.insert(
            "/v2/pack-manifest.json".to_string(),
            build_manifest(
                "2.85.2",
                "idx-v2",
                "mods/blockfield-client-2.85.2.jar",
                &jar_v2,
                &v2_sha256,
                &v2_sha512,
                true,
            ),
        );
        routes2.insert("/v2/pack-chunks.bin".to_string(), chunks_bin);
        routes2.insert("/v1/small-files.tar.gz".to_string(), bundle_bytes.clone());
        routes2.insert("/v2/small-files.tar.gz".to_string(), bundle_bytes);
        routes2.insert(
            "/v1/files/mods/blockfield-client-2.85.1.jar".to_string(),
            jar_v1,
        );
        routes2.insert(
            "/v2/files/mods/blockfield-client-2.85.2.jar".to_string(),
            jar_v2.clone(),
        );
        let (base_url, _hits, server_handle) = start_test_http_server(routes2);
        let _ = hits;

        let downloader = Downloader::new(Arc::new(|_| {}), Arc::new(|_, _| {}), noop_guard_sink());

        // 1. Cold install v1 into Game: must use small-files bundle!
        let r1 = sync_pack(PackSyncOptions {
            game_dir: &game_dir,
            app_data_dir: &app_data,
            pack_url: &format!("{base_url}/v1/pack.toml"),
            expected_version: "2.85.1",
            expected_index_hash: "idx-v1",
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        assert!(r1.used_small_bundle);
        assert!(game_dir.join("tacz/gun_0.json").is_file());
        assert!(game_dir.join("mods/blockfield-client-2.85.1.jar").is_file());

        // Edit preserved config to verify updates never overwrite player settings.
        fs::write(game_dir.join("config/user.toml"), b"custom = 99\n").unwrap();

        // 2. Update v1 -> v2: must use Range-delta (>90% reused), prune v1 jar, keep preserved config!
        let r2 = sync_pack(PackSyncOptions {
            game_dir: &game_dir,
            app_data_dir: &app_data,
            pack_url: &format!("{base_url}/v2/pack.toml"),
            expected_version: "2.85.2",
            expected_index_hash: "idx-v2",
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        assert_eq!(r2.delta_files, 1);
        assert!(r2.bytes_saved_by_delta > 40 * 1024);
        assert!(r2.bytes_downloaded < 10 * 1024);
        assert_eq!(r2.pruned_files, 1);
        assert!(!game_dir.join("mods/blockfield-client-2.85.1.jar").exists());
        assert_eq!(
            fs::read(game_dir.join("mods/blockfield-client-2.85.2.jar")).unwrap(),
            jar_v2
        );
        assert_eq!(
            fs::read(game_dir.join("config/user.toml")).unwrap(),
            b"custom = 99\n"
        );

        // 3. Install Workshop on v2: 100% CAS hits, 0 bytes downloaded!
        let r3 = sync_pack(PackSyncOptions {
            game_dir: &ws_dir,
            app_data_dir: &app_data,
            pack_url: &format!("{base_url}/v2/pack.toml"),
            expected_version: "2.85.2",
            expected_index_hash: "idx-v2",
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        assert_eq!(r3.bytes_downloaded, 0);
        assert_eq!(r3.cas_hits, 14);
        // Workshop's mutable config must have default content, NOT Game's edit.
        assert_eq!(
            fs::read(ws_dir.join("config/user.toml")).unwrap(),
            b"default = true\n"
        );

        let _ = reqwest::get(format!("{base_url}/__shutdown")).await;
        server_handle.join().unwrap();
    }

    #[test]
    fn corrupt_native_state_fails_closed_without_recursing() {
        let tmp = tempfile::tempdir().unwrap();
        let game_dir = tmp.path().join("game");
        let app_data = tmp.path().join("app");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&app_data).unwrap();
        fs::write(game_dir.join(PACK_STATE_FILE), b"{ not valid json").unwrap();

        let (has_state, bad) = installed_files::pack_check_status(&game_dir, &app_data);
        assert!(!has_state);
        assert!(bad.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn safe_pack_path_rejects_symlinked_parent_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let game_dir = tmp.path().join("game");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, game_dir.join("mods")).unwrap();

        assert!(safe_pack_path(&game_dir, "mods/evil.jar").is_err());
        assert!(safe_pack_path(&game_dir, "config/ok.toml").is_ok());
    }

    #[tokio::test]
    async fn sync_pack_reports_external_cdn_source_for_unmirrored_mod() {
        use sha2::Digest;

        let tmp = tempfile::tempdir().unwrap();
        let game_dir = tmp.path().join("game");
        let app_data = tmp.path().join("app");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&app_data).unwrap();

        let ext_bytes = vec![0x42u8; 4096];
        let ext_sha256 = crate::download::hex_digest(&sha2::Sha256::digest(&ext_bytes));
        let ext_sha512 = crate::download::hex_digest(&sha2::Sha512::digest(&ext_bytes));

        // External CDN server (e.g. cdn.modrinth.com) — bound on localhost so
        // its host differs from the 127.0.0.1 mirror.
        let mut ext_routes = StdHashMap::new();
        ext_routes.insert("/data/licensed.jar".to_string(), ext_bytes.clone());
        let (ext_base, _, ext_handle) = start_test_http_server(ext_routes);
        let ext_url = ext_base.replace("127.0.0.1", "localhost") + "/data/licensed.jar";

        // Pack host + mirrors.json advertising Cloudflare R2 (which does NOT
        // host the licensed mod).
        let manifest_json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "2.85.9",
            "indexHash": "idx-ext",
            "minecraft": "1.21.1",
            "loader": "0.19.3",
            "files": [{
                "path": "mods/licensed.jar",
                "size": ext_bytes.len(),
                "sha256": ext_sha256,
                "r2Key": "",
                "hashFormat": "sha512",
                "hash": ext_sha512,
                "fallbackPath": ext_url,
                "side": "both",
                "preserve": false,
                "inSmallBundle": false,
                "chunked": false
            }]
        }))
        .unwrap();
        let mirrors_json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "mirrors": [{"name": "Cloudflare R2", "url": "http://127.0.0.1:9/r2/{hash}"}]
        }))
        .unwrap();
        let mut pack_routes = StdHashMap::new();
        pack_routes.insert("/pack-manifest.json".to_string(), manifest_json);
        pack_routes.insert("/mirrors.json".to_string(), mirrors_json);
        let (pack_base, _, pack_handle) = start_test_http_server(pack_routes);

        let progress_events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress_sink_events = progress_events.clone();
        let downloader = Downloader::new(
            Arc::new(move |payload| progress_sink_events.lock().unwrap().push(payload)),
            Arc::new(|_, _| {}),
            noop_guard_sink(),
        );
        let mirror_events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mirror_sink_events = mirror_events.clone();

        let report = sync_pack(PackSyncOptions {
            game_dir: &game_dir,
            app_data_dir: &app_data,
            pack_url: &format!("{pack_base}/pack.toml"),
            expected_version: "2.85.9",
            expected_index_hash: "idx-ext",
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(move |name, _| mirror_sink_events.lock().unwrap().push(name)),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();

        assert_eq!(report.downloaded_files, 1);
        assert_eq!(
            fs::read(game_dir.join("mods/licensed.jar")).unwrap(),
            ext_bytes
        );

        {
            let mirrors_seen = mirror_events.lock().unwrap();
            assert_eq!(
                mirrors_seen.last().map(String::as_str),
                Some("localhost"),
                "external-only transfer must switch active mirror label away from Cloudflare R2: {mirrors_seen:?}"
            );
            let progress_seen = progress_events.lock().unwrap();
            let mod_sources: Vec<_> = progress_seen
                .iter()
                .filter(|e| e.file_path == "mods/licensed.jar")
                .filter_map(|e| e.source.as_deref())
                .collect();
            assert!(
                !mod_sources.is_empty() && mod_sources.iter().all(|s| *s == "localhost"),
                "expected external CDN host in progress events, got {mod_sources:?}"
            );
        }

        let _ = reqwest::get(format!("{pack_base}/__shutdown")).await;
        let _ = reqwest::get(format!("{ext_base}/__shutdown")).await;
        pack_handle.join().unwrap();
        ext_handle.join().unwrap();
    }
}
