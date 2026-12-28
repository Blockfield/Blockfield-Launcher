use crate::download::Downloader;
use launcher_core::atomic_file;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

const RECORD: &str = "installed-files.json";
const HASH_BUF_LEN: usize = 64 * 1024;

fn parallel_workers(items: usize) -> usize {
    if items <= 1 {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(items)
        .min(16)
}

pub fn is_active() -> bool {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

#[derive(Default, Serialize, Deserialize)]
struct Record {
    directories: BTreeMap<PathBuf, BTreeMap<String, String>>,
}

struct Tracking {
    path: PathBuf,
    root: PathBuf,
    record: Record,
}

// ponytail: one installation at a time, matching LauncherAppState.operation; split if installs become concurrent.
static ACTIVE: Mutex<Option<Tracking>> = Mutex::new(None);

pub struct Session;

pub fn begin(app_data: &Path, root: &Path) -> Result<Option<Session>, String> {
    if launcher_core::dev::is_dev_build() {
        return Ok(None);
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    if root.parent().is_none() {
        return Err("Cannot track a filesystem root".into());
    }
    let path = app_data.join(RECORD);
    let mut record = load_or_reset(&path)?;
    record.directories.entry(root.clone()).or_default();
    let mut active = ACTIVE.lock().map_err(|e| e.to_string())?;
    if active.is_some() {
        return Err("Another installation is being tracked".into());
    }
    *active = Some(Tracking { path, root, record });
    Ok(Some(Session))
}

impl Drop for Session {
    fn drop(&mut self) {
        let tracking = ACTIVE.lock().unwrap().take();
        if let Some(tracking) = tracking {
            if let Err(error) = save(&tracking.path, &tracking.record) {
                log::error!("Cannot save downloaded-file ownership: {error}");
            }
        }
    }
}

pub struct Write(Option<(PathBuf, String)>);

impl Write {
    pub fn new(path: &Path) -> Self {
        let mut active = ACTIVE.lock().unwrap();
        let Some(tracking) = active.as_mut() else {
            return Self(None);
        };
        let Some(relative) = relative_file(&tracking.root, path) else {
            return Self(None);
        };
        let files = tracking.record.directories.get_mut(&tracking.root).unwrap();
        let eligible = match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Ok(metadata) if metadata.is_file() && !is_link(&metadata) => {
                files.get(&relative).is_some_and(|hash| {
                    Downloader::sha256_file(path).is_ok_and(|value| value == *hash)
                })
            }
            _ => false,
        };
        if !eligible {
            files.remove(&relative);
        }
        Self(eligible.then(|| (tracking.root.clone(), relative)))
    }

    pub fn finish(self) {
        self.finish_with_sha256(None);
    }

    pub fn finish_with_sha256(self, sha256: Option<&str>) {
        let Some((root, relative)) = self.0 else {
            return;
        };
        record_file_with_hash(&root, &relative, sha256);
    }
}

pub fn write(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let owned = Write::new(path);
    fs::write(path, contents)?;
    owned.finish();
    Ok(())
}

/// Directories owned by the Minecraft/Java runtime or game output, never by packwiz.
fn is_non_pack_top_dir(name: &str) -> bool {
    matches!(
        name,
        "assets"
            | "libraries"
            | "versions"
            | "java"
            | "natives"
            | "logs"
            | "crash-reports"
            | "saves"
            | "screenshots"
            | ".packwiz-downloads"
    )
}

pub struct ExternalInstall {
    active: bool,
    root: PathBuf,
    existing: BTreeSet<String>,
    updates: BTreeMap<String, Write>,
    /// Verified `(mtime_ns, size, sha256)` of tracked files before the external tool ran,
    /// so untouched mods skip redundant SHA-256 re-hashing in `finish_pack`.
    pre_verified: HashMap<String, (PackStat, String)>,
}

impl ExternalInstall {
    pub fn new(root: &Path, scope: &str) -> Result<Self, String> {
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        if !is_active() {
            return Ok(Self {
                active: false,
                root,
                existing: BTreeSet::new(),
                updates: BTreeMap::new(),
                pre_verified: HashMap::new(),
            });
        }
        let pack_files_set: BTreeSet<String> = if scope.is_empty() {
            pack_files(&root).into_iter().map(|(f, _, _)| f).collect()
        } else {
            BTreeSet::new()
        };
        let tracked_snapshot: Option<Vec<(String, String)>> = {
            let active = ACTIVE.lock().unwrap();
            match active.as_ref() {
                Some(tracking) if tracking.root == root => {
                    let entries = tracking
                        .record
                        .directories
                        .get(&root)
                        .map(|files| {
                            files
                                .iter()
                                .filter(|(path, _)| {
                                    if scope.is_empty() {
                                        path.as_str() == "packwiz.json"
                                            || pack_files_set.contains(path.as_str())
                                    } else {
                                        Path::new(path).starts_with(scope)
                                    }
                                })
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(entries)
                }
                _ => None,
            }
        };
        let Some(tracked) = tracked_snapshot else {
            return Ok(Self {
                active: false,
                root,
                existing: BTreeSet::new(),
                updates: BTreeMap::new(),
                pre_verified: HashMap::new(),
            });
        };

        let mut existing = BTreeSet::new();
        let skip_runtime_dirs = scope.is_empty();
        inventory_fast(&root.join(scope), scope, skip_runtime_dirs, &mut existing)?;

        // Check eligibility of every tracked file in parallel without holding `ACTIVE`.
        struct PreVerifyOutcome {
            relative: String,
            eligible: bool,
            stat_hash: Option<(PackStat, String)>,
        }
        let workers = parallel_workers(tracked.len());
        let cursor = AtomicUsize::new(0);
        let results: Vec<PreVerifyOutcome> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let root_ref = &root;
                let tracked_ref = &tracked;
                let cursor_ref = &cursor;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some((relative, expected_hash)) = tracked_ref.get(idx) else {
                            break;
                        };
                        let path = root_ref.join(relative);
                        let (eligible, stat_hash) = match fs::symlink_metadata(&path) {
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                (true, None)
                            }
                            Ok(metadata) if metadata.is_file() && !is_link(&metadata) => {
                                match Downloader::sha256_file(&path) {
                                    Ok(actual) if actual == *expected_hash => {
                                        let stat = stat_from_metadata(&metadata);
                                        (true, stat.map(|st| (st, actual)))
                                    }
                                    _ => (false, None),
                                }
                            }
                            _ => (false, None),
                        };
                        local.push(PreVerifyOutcome {
                            relative: relative.clone(),
                            eligible,
                            stat_hash,
                        });
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(tracked.len());
            for h in handles {
                if let Ok(mut chunk) = h.join() {
                    all.append(&mut chunk);
                }
            }
            all
        });

        let mut updates = BTreeMap::new();
        let mut pre_verified = HashMap::new();
        {
            let mut active = ACTIVE.lock().unwrap();
            let mut files = active
                .as_mut()
                .filter(|t| t.root == root)
                .and_then(|t| t.record.directories.get_mut(&root));
            for outcome in results {
                if outcome.eligible {
                    if let Some(sh) = outcome.stat_hash {
                        pre_verified.insert(outcome.relative.clone(), sh);
                    }
                    updates.insert(
                        outcome.relative.clone(),
                        Write(Some((root.clone(), outcome.relative))),
                    );
                } else {
                    if let Some(files) = files.as_deref_mut() {
                        files.remove(&outcome.relative);
                    }
                    updates.insert(outcome.relative, Write(None));
                }
            }
        }

        Ok(Self {
            active: true,
            root,
            existing,
            updates,
            pre_verified,
        })
    }

    pub fn finish(mut self, paths: impl IntoIterator<Item = PathBuf>) {
        if !self.active {
            return;
        }
        let mut to_record = Vec::new();
        for path in paths {
            if let Some(relative) = relative_file(&self.root, &path) {
                if let Some(owned) = self.updates.remove(&relative) {
                    if let Some((_, rel)) = owned.0 {
                        to_record.push(rel);
                    }
                } else if !self.existing.contains(&relative) {
                    to_record.push(relative);
                }
            }
        }
        record_files_parallel(&self.root, to_record);
    }

    pub fn finish_pack(mut self) {
        if !self.active {
            return;
        }
        let entries = pack_files(&self.root);
        let mut safe_dirs = HashMap::new();
        struct PackCandidate {
            relative: String,
            path: PathBuf,
            stat: PackStat,
            hash_type: String,
            hash_value: String,
            pre: Option<(PackStat, String)>,
            can_track: bool,
        }
        let mut candidates = Vec::with_capacity(entries.len());
        for (relative, hash_type, hash_value) in entries {
            let Some((path, stat)) = safe_file_stat_cached(&self.root, &relative, &mut safe_dirs)
            else {
                continue;
            };
            let can_track = if let Some(owned) = self.updates.remove(&relative) {
                owned.0.is_some()
            } else {
                !self.existing.contains(&relative)
            };
            let pre = self.pre_verified.get(&relative).cloned();
            candidates.push(PackCandidate {
                relative,
                path,
                stat,
                hash_type,
                hash_value,
                pre,
                can_track,
            });
        }

        let workers = parallel_workers(candidates.len());
        let cursor = AtomicUsize::new(0);
        let recorded: Vec<(String, String)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let candidates_ref = &candidates;
                let cursor_ref = &cursor;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(cand) = candidates_ref.get(idx) else {
                            break;
                        };
                        if !cand.can_track {
                            continue;
                        }
                        // Fast path: untouched tracked file with matching sha256.
                        if let Some((pre_stat, pre_sha)) = &cand.pre {
                            if *pre_stat == cand.stat
                                && cand.hash_type == "sha256"
                                && pre_sha.eq_ignore_ascii_case(&cand.hash_value)
                            {
                                local.push((cand.relative.clone(), pre_sha.clone()));
                                continue;
                            }
                        }
                        if cand.hash_type == "sha256" {
                            if let Ok(actual) = Downloader::sha256_file(&cand.path) {
                                if actual.eq_ignore_ascii_case(&cand.hash_value) {
                                    local.push((cand.relative.clone(), actual));
                                }
                            }
                        } else if pack_hash_matches_typed(
                            &cand.path,
                            &cand.hash_type,
                            &cand.hash_value,
                        ) {
                            if let Some((pre_stat, pre_sha)) = &cand.pre {
                                if *pre_stat == cand.stat {
                                    local.push((cand.relative.clone(), pre_sha.clone()));
                                    continue;
                                }
                            }
                            if let Ok(actual) = Downloader::sha256_file(&cand.path) {
                                local.push((cand.relative.clone(), actual));
                            }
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

        // Track packwiz.json itself if eligible.
        let mut all_recorded = recorded;
        let manifest_can_track = if let Some(owned) = self.updates.remove("packwiz.json") {
            owned.0.is_some()
        } else {
            !self.existing.contains("packwiz.json")
        };
        if manifest_can_track {
            if let Some(path) = safe_file(&self.root, "packwiz.json") {
                if let Ok(hash) = Downloader::sha256_file(&path) {
                    all_recorded.push(("packwiz.json".to_string(), hash));
                }
            }
        }

        if !all_recorded.is_empty() {
            if let Some(tracking) = ACTIVE.lock().unwrap().as_mut() {
                if tracking.root == self.root {
                    let map = tracking.record.directories.get_mut(&self.root).unwrap();
                    for (rel, hash) in all_recorded {
                        map.insert(rel, hash);
                    }
                }
            }
        }
    }

    pub fn finish_tree(mut self, tree: &Path) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        let tree_rel = relative_file(&self.root, tree).unwrap_or_default();
        let mut files = BTreeSet::new();
        inventory_fast(tree, &tree_rel, false, &mut files)?;
        let mut to_record = Vec::new();
        for relative in files {
            if let Some(owned) = self.updates.remove(&relative) {
                if let Some((_, rel)) = owned.0 {
                    to_record.push(rel);
                }
            } else if !self.existing.contains(&relative) {
                to_record.push(relative);
            }
        }
        record_files_parallel(&self.root, to_record);
        Ok(())
    }
}

fn record_files_parallel(root: &Path, relatives: Vec<String>) {
    if relatives.is_empty() {
        return;
    }
    let mut safe_dirs = HashMap::new();
    let targets: Vec<(String, PathBuf)> = relatives
        .into_iter()
        .filter_map(|rel| {
            let (path, _) = safe_file_stat_cached(root, &rel, &mut safe_dirs)?;
            Some((rel, path))
        })
        .collect();
    if targets.is_empty() {
        return;
    }
    let workers = parallel_workers(targets.len());
    let cursor = AtomicUsize::new(0);
    let hashed: Vec<(String, String)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let targets_ref = &targets;
            let cursor_ref = &cursor;
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    let Some((rel, path)) = targets_ref.get(idx) else {
                        break;
                    };
                    if let Ok(hash) = Downloader::sha256_file(path) {
                        local.push((rel.clone(), hash));
                    }
                }
                local
            }));
        }
        let mut all = Vec::with_capacity(targets.len());
        for h in handles {
            if let Ok(mut chunk) = h.join() {
                all.append(&mut chunk);
            }
        }
        all
    });
    if let Some(tracking) = ACTIVE.lock().unwrap().as_mut() {
        if tracking.root == root {
            let map = tracking.record.directories.get_mut(root).unwrap();
            for (rel, hash) in hashed {
                map.insert(rel, hash);
            }
        }
    }
}

fn pack_files(root: &Path) -> Vec<(String, String, String)> {
    fs::read(root.join("packwiz.json"))
        .ok()
        .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok())
        .and_then(|json| json["cachedFiles"].as_object().cloned())
        .map(|files| {
            files
                .values()
                .filter_map(|file| {
                    let path = file["cachedLocation"]
                        .as_str()
                        .filter(|path| valid_relative(path))?;
                    let expected = if file["linkedFileHash"].is_object() {
                        &file["linkedFileHash"]
                    } else {
                        &file["hash"]
                    };
                    let hash_type = expected["type"].as_str().unwrap_or_default().to_string();
                    let hash_value = expected["value"].as_str().unwrap_or_default().to_string();
                    Some((path.into(), hash_type, hash_value))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

const PACK_HASH_CACHE: &str = ".blockfield-pack-hash-cache.json";

/// Verified-good pack files, so repeat checks are stats only: relative path
/// inside the game dir -> (mtime nanos, size, expected hash) at verification time.
#[derive(Clone, Default, Serialize, Deserialize)]
struct PackHashCache {
    dirs: BTreeMap<PathBuf, PackDirCache>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct PackDirCache {
    packwiz_mtime_ns: u128,
    files: BTreeMap<String, PackStat>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct PackStat {
    mtime_ns: u128,
    size: u64,
    #[serde(default)]
    hash_type: String,
    #[serde(default)]
    hash_value: String,
}

impl PackStat {
    fn matches_disk_and_expected(
        &self,
        disk: &PackStat,
        hash_type: &str,
        hash_value: &str,
    ) -> bool {
        self.mtime_ns == disk.mtime_ns
            && self.size == disk.size
            && !self.hash_type.is_empty()
            && self.hash_type == hash_type
            && self.hash_value.eq_ignore_ascii_case(hash_value)
    }
}

struct CachedPackFile {
    cache_file_stamp: (u128, u64),
    cache: PackHashCache,
}

static PACK_HASH_CACHE_MEM: LazyLock<Mutex<HashMap<PathBuf, CachedPackFile>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn stat_from_metadata(metadata: &fs::Metadata) -> Option<PackStat> {
    if !metadata.is_file() {
        return None;
    }
    let mtime_ns = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(PackStat {
        mtime_ns,
        size: metadata.len(),
        hash_type: String::new(),
        hash_value: String::new(),
    })
}

fn file_stat(path: &Path) -> Option<PackStat> {
    let metadata = fs::metadata(path).ok()?;
    stat_from_metadata(&metadata)
}

/// Record already-verified `(relative, sha256)` pairs into the active install session
/// without re-hashing files on disk.
///
/// `newly_written` are files materialized/written by the launcher in this sync (always owned).
/// `existing_matched` are pre-existing files that already satisfied the manifest: their hash is
/// refreshed ONLY if the launcher already owned them, so manually placed user files are never claimed.
pub fn record_prehashed_files(
    root: &Path,
    newly_written: Vec<(String, String)>,
    existing_matched: Vec<(String, String)>,
) {
    if newly_written.is_empty() && existing_matched.is_empty() {
        return;
    }
    let Ok(canonical) = root.canonicalize() else {
        return;
    };
    if let Some(tracking) = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if tracking.root == canonical {
            let map = tracking.record.directories.entry(canonical).or_default();
            for (rel, sha) in newly_written {
                if valid_relative(&rel) && !sha.is_empty() {
                    map.insert(rel, sha);
                }
            }
            for (rel, sha) in existing_matched {
                if valid_relative(&rel) && !sha.is_empty() && map.contains_key(&rel) {
                    map.insert(rel, sha);
                }
            }
        }
    }
}

/// Real hash check of the installed pack files against `.blockfield-pack-state.json`
/// (or legacy `packwiz.json` prior to the first native sync): a same-size corruption is
/// detected, while unchanged files (mtime+size match) are not re-hashed. Game-mutable
/// files are skipped.
pub fn pack_files_valid(root: &Path, app_data: &Path) -> bool {
    let (checked, bad) = pack_check_status(root, app_data);
    checked && bad.is_empty()
}

/// Checked entries that are missing or hash-mismatched, as game-dir-relative paths.
pub fn pack_files_bad(root: &Path, app_data: &Path) -> Vec<String> {
    pack_check_status(root, app_data).1
}

/// Legacy `packwiz.json`-only check (never dispatches back into native state).
pub(crate) fn legacy_pack_check_status(root: &Path, app_data: &Path) -> (bool, Vec<String>) {
    pack_check(root, app_data)
}

/// Single-pass check returning `(has_manifest, bad_files)`.
pub fn pack_check_status(root: &Path, app_data: &Path) -> (bool, Vec<String>) {
    if root.join(crate::pack_sync::PACK_STATE_FILE).exists() {
        return crate::pack_sync::check_installed_pack(root, app_data, false);
    }
    legacy_pack_check_status(root, app_data)
}

fn load_pack_cache(cache_path: &Path) -> PackHashCache {
    let disk_stamp = file_stat(cache_path).map(|s| (s.mtime_ns, s.size));
    let mut mem = PACK_HASH_CACHE_MEM
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match disk_stamp {
        None => {
            mem.remove(cache_path);
            PackHashCache::default()
        }
        Some(stamp) => {
            if let Some(entry) = mem.get(cache_path) {
                if entry.cache_file_stamp == stamp {
                    return entry.cache.clone();
                }
            }
            let parsed: PackHashCache = fs::read(cache_path)
                .ok()
                .and_then(|data| serde_json::from_slice(&data).ok())
                .unwrap_or_default();
            mem.insert(
                cache_path.to_path_buf(),
                CachedPackFile {
                    cache_file_stamp: stamp,
                    cache: parsed.clone(),
                },
            );
            parsed
        }
    }
}

fn save_pack_cache(app_data: &Path, cache_path: &Path, cache: PackHashCache) {
    if fs::create_dir_all(app_data).is_ok() {
        if let Ok(bytes) = serde_json::to_vec(&cache) {
            if fs::write(cache_path, bytes).is_ok() {
                let stamp = file_stat(cache_path)
                    .map(|s| (s.mtime_ns, s.size))
                    .unwrap_or((0, 0));
                PACK_HASH_CACHE_MEM
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        cache_path.to_path_buf(),
                        CachedPackFile {
                            cache_file_stamp: stamp,
                            cache,
                        },
                    );
            }
        }
    }
}

fn pack_check(root: &Path, app_data: &Path) -> (bool, Vec<String>) {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let files = pack_files(&root);
    if files.is_empty() {
        return (false, Vec::new());
    }
    let packwiz_mtime = file_stat(&root.join("packwiz.json"))
        .map(|stat| stat.mtime_ns)
        .unwrap_or(0);
    let cache_path = app_data.join(PACK_HASH_CACHE);
    let mut cache = load_pack_cache(&cache_path);
    let mut dirty = false;
    let dir = cache.dirs.entry(root.clone()).or_default();
    if dir.packwiz_mtime_ns != packwiz_mtime {
        // Keep verified entries for unchanged files instead of wiping the whole cache
        // on every 1-mod update; only prune entries removed from packwiz.json.
        let active_paths: BTreeSet<&str> = files.iter().map(|(r, _, _)| r.as_str()).collect();
        let before = dir.files.len();
        dir.files.retain(|k, _| active_paths.contains(k.as_str()));
        if dir.files.len() != before || dir.packwiz_mtime_ns != packwiz_mtime {
            dirty = true;
        }
        dir.packwiz_mtime_ns = packwiz_mtime;
    }

    let mut safe_dirs = HashMap::new();
    let mut bad = Vec::new();
    let mut to_hash: Vec<(usize, PathBuf, PackStat)> = Vec::new();

    for (idx, (relative, hash_type, hash_value)) in files.iter().enumerate() {
        if game_mutable(relative) {
            continue;
        }
        match safe_file_stat_cached(&root, relative, &mut safe_dirs) {
            Some((path, stat)) => {
                if dir.files.get(relative).is_some_and(|cached| {
                    cached.matches_disk_and_expected(&stat, hash_type, hash_value)
                }) {
                    continue;
                }
                to_hash.push((idx, path, stat));
            }
            None => {
                if dir.files.remove(relative).is_some() {
                    dirty = true;
                }
                bad.push(relative.clone());
            }
        }
    }

    if !to_hash.is_empty() {
        let workers = parallel_workers(to_hash.len());
        let cursor = AtomicUsize::new(0);
        let hashed: Vec<(usize, bool, PackStat)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let files_ref = &files;
                let to_hash_ref = &to_hash;
                let cursor_ref = &cursor;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let pos = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some((idx, path, stat)) = to_hash_ref.get(pos) else {
                            break;
                        };
                        let (_, hash_type, hash_value) = &files_ref[*idx];
                        let ok = pack_hash_matches_typed(path, hash_type, hash_value);
                        local.push((*idx, ok, stat.clone()));
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(to_hash.len());
            for h in handles {
                if let Ok(mut chunk) = h.join() {
                    all.append(&mut chunk);
                }
            }
            all
        });

        for (idx, ok, mut stat) in hashed {
            let (relative, hash_type, hash_value) = &files[idx];
            if ok {
                stat.hash_type.clone_from(hash_type);
                stat.hash_value.clone_from(hash_value);
                dir.files.insert(relative.clone(), stat);
                dirty = true;
            } else {
                if dir.files.remove(relative).is_some() {
                    dirty = true;
                }
                bad.push(relative.clone());
            }
        }
    }

    if dirty {
        save_pack_cache(app_data, &cache_path, cache);
    }
    (true, bad)
}

/// Deletes missing/mismatched checked files and drops their `packwiz.json`
/// entries, so the installer downloads them again instead of trusting its
/// stale hashes and reporting "already up to date". Returns the removed
/// game-dir-relative paths plus the ones whose removal failed: a failed
/// entry stays in the manifest so the next check still fails instead of
/// reporting success with a damaged file. Game-mutable files are never touched.
pub fn drop_bad_pack_files(root: &Path, app_data: &Path) -> (Vec<String>, Vec<String>) {
    let bad = pack_files_bad(root, app_data);
    drop_given_bad_pack_files(root, &bad)
}

pub fn drop_given_bad_pack_files(root: &Path, bad: &[String]) -> (Vec<String>, Vec<String>) {
    if bad.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for relative in bad {
        // Deleted through the same guard as the check: symlinks and escapes
        // are never followed or removed.
        if let Some(path) = safe_file(&root, relative) {
            if let Err(error) = fs::remove_file(&path) {
                log::error!("Cannot remove damaged pack file {relative}: {error}");
                failed.push(relative.clone());
                continue;
            }
        } else if truly_absent(&root, relative) {
            // Nothing on disk: no removal needed, the entry can go.
        } else {
            // Any blocker (symlink, special file, non-dir parent, directory)
            // stays on disk: keep the entry so the next check still fails.
            log::error!("Cannot remove damaged pack file {relative}: blocked, entry kept");
            failed.push(relative.clone());
            continue;
        }
        removed.push(relative.clone());
    }
    let doomed: BTreeSet<&str> = removed.iter().map(String::as_str).collect();
    let manifest = root.join("packwiz.json");
    if let Ok(data) = fs::read(&manifest) {
        if let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&data) {
            if let Some(files) = json.get_mut("cachedFiles").and_then(|v| v.as_object_mut()) {
                files.retain(|_, entry| {
                    entry
                        .get("cachedLocation")
                        .and_then(serde_json::Value::as_str)
                        .is_none_or(|path| !doomed.contains(path))
                });
                let _ = fs::write(&manifest, serde_json::to_vec(&json).unwrap_or_default());
            }
        }
    }
    (removed, failed)
}

/// True when nothing stands at `relative`: lstat reports NotFound while every
/// parent is a real directory (no symlinks, no files). Anything else — a
/// symlink, special file, non-directory parent or directory at the path — is
/// a blocker that stays on disk, so the entry must stay too.
fn truly_absent(root: &Path, relative: &str) -> bool {
    if !valid_relative(relative) {
        return false;
    }
    let mut full = root.to_path_buf();
    for part in relative.split('/') {
        full.push(part);
    }
    // lstat only: never follow a link, and only NotFound means absent.
    if !matches!(
        fs::symlink_metadata(&full).map(|_| ()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ) {
        return false;
    }
    let mut parent = root.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        parent.push(part);
        let Ok(metadata) = fs::symlink_metadata(&parent) else {
            return false;
        };
        if is_link(&metadata) || !metadata.is_dir() {
            return false;
        }
    }
    true
}

fn record_file_with_hash(root: &Path, relative: &str, precomputed_sha256: Option<&str>) {
    let Some(path) = safe_file(root, relative) else {
        return;
    };
    let hash = match precomputed_sha256 {
        Some(hash) => hash.to_string(),
        None => {
            let Ok(hash) = Downloader::sha256_file(&path) else {
                return;
            };
            hash
        }
    };
    if let Some(tracking) = ACTIVE.lock().unwrap().as_mut() {
        if tracking.root == root {
            tracking
                .record
                .directories
                .get_mut(root)
                .unwrap()
                .insert(relative.into(), hash);
        }
    }
}

pub fn cleanup_partials(root: &Path) {
    let Ok(root) = root.canonicalize() else {
        return;
    };
    let active = ACTIVE.lock().unwrap();
    let Some(files) = active
        .as_ref()
        .and_then(|tracking| tracking.record.directories.get(&root))
    else {
        return;
    };
    for (relative, expected) in files.iter().filter(|(path, _)| path.ends_with(".part")) {
        if let Some(path) = safe_file(&root, relative) {
            if Downloader::sha256_file(&path).is_ok_and(|hash| hash == *expected) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Files the game itself rewrites: mods add default keys to their configs at
/// start, the client saves options and the server list. packwiz keeps their
/// index hash and reports "up to date", so checking them would block every
/// launch after the first one.
pub(crate) fn is_game_mutable(relative: &str) -> bool {
    game_mutable(relative)
}

fn game_mutable(relative: &str) -> bool {
    relative.starts_with("config/") || matches!(relative, "options.txt" | "servers.dat")
}

fn stream_digest_sha256(file: &mut fs::File) -> std::io::Result<String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; HASH_BUF_LEN];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::download::hex_digest(&hasher.finalize()))
}

fn stream_digest_sha512(file: &mut fs::File) -> std::io::Result<String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha512::new();
    let mut buf = [0u8; HASH_BUF_LEN];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::download::hex_digest(&hasher.finalize()))
}

fn stream_digest_sha1(file: &mut fs::File) -> std::io::Result<String> {
    use sha1::Digest;
    let mut hasher = sha1::Sha1::new();
    let mut buf = [0u8; HASH_BUF_LEN];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::download::hex_digest(&hasher.finalize()))
}

fn stream_digest_md5(file: &mut fs::File) -> std::io::Result<String> {
    use md5::Digest;
    let mut hasher = md5::Md5::new();
    let mut buf = [0u8; HASH_BUF_LEN];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::download::hex_digest(&hasher.finalize()))
}

fn pack_hash_matches_typed(path: &Path, hash_type: &str, expected_value: &str) -> bool {
    if expected_value.is_empty() {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let hash = match hash_type {
        "sha256" => stream_digest_sha256(&mut file),
        "sha512" => stream_digest_sha512(&mut file),
        "sha1" => stream_digest_sha1(&mut file),
        "md5" => stream_digest_md5(&mut file),
        _ => return false,
    };
    hash.is_ok_and(|actual| actual.eq_ignore_ascii_case(expected_value))
}

#[cfg(test)]
fn pack_hash_matches(path: &Path, expected: &serde_json::Value) -> bool {
    let (Some(hash_type), Some(value)) = (expected["type"].as_str(), expected["value"].as_str())
    else {
        return false;
    };
    pack_hash_matches_typed(path, hash_type, value)
}

/// Fast recursive inventory without per-file `canonicalize()` syscalls:
/// `root` is already canonicalized and every symlink is skipped, so incremental
/// relative paths stay confined inside `root`.
fn inventory_fast(
    directory: &Path,
    rel_prefix: &str,
    skip_non_pack_top: bool,
    files: &mut BTreeSet<String>,
) -> Result<(), String> {
    let Ok(meta) = fs::symlink_metadata(directory) else {
        return Ok(());
    };
    if is_link(&meta) || !meta.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(directory).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if is_link(&metadata) {
            continue;
        }
        if skip_non_pack_top
            && rel_prefix.is_empty()
            && metadata.is_dir()
            && is_non_pack_top_dir(name)
        {
            continue;
        }
        let relative = if rel_prefix.is_empty() {
            name.to_string()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if !valid_relative(&relative) {
            continue;
        }
        if metadata.is_dir() {
            inventory_fast(&path, &relative, false, files)?;
        } else if metadata.is_file() {
            files.insert(relative);
        }
    }
    Ok(())
}

/// Manifest- or index-derived relative paths must stay inside their root:
/// no absolute paths, no `.`/`..`/empty components, no separators that
/// escape the join. Same rule the installer tracker enforces.
pub(crate) fn valid_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn relative_file(root: &Path, path: &Path) -> Option<String> {
    let mut ancestor = path;
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        suffix.push(ancestor.file_name()?);
        ancestor = ancestor.parent()?;
    }
    let mut resolved = ancestor.canonicalize().ok()?;
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    let relative = resolved
        .strip_prefix(root)
        .ok()?
        .to_str()?
        .replace('\\', "/");
    valid_relative(&relative).then_some(relative)
}

fn safe_dir_cached(root: &Path, dir_rel: &str, safe_dirs: &mut HashMap<String, bool>) -> bool {
    if let Some(&ok) = safe_dirs.get(dir_rel) {
        return ok;
    }
    let mut path = root.to_path_buf();
    let mut prefix = String::new();
    for part in dir_rel.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        path.push(part);
        if let Some(&ok) = safe_dirs.get(&prefix) {
            if !ok {
                return false;
            }
            continue;
        }
        let ok = fs::symlink_metadata(&path)
            .is_ok_and(|metadata| !is_link(&metadata) && metadata.is_dir());
        safe_dirs.insert(prefix.clone(), ok);
        if !ok {
            return false;
        }
    }
    true
}

fn safe_file_stat_cached(
    root: &Path,
    relative: &str,
    safe_dirs: &mut HashMap<String, bool>,
) -> Option<(PathBuf, PackStat)> {
    if !valid_relative(relative) {
        return None;
    }
    if let Some((parent, _)) = relative.rsplit_once('/') {
        if !safe_dir_cached(root, parent, safe_dirs) {
            return None;
        }
    }
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if is_link(&metadata) {
        return None;
    }
    let stat = stat_from_metadata(&metadata)?;
    Some((path, stat))
}

fn safe_file(root: &Path, relative: &str) -> Option<PathBuf> {
    if !valid_relative(relative) {
        return None;
    }
    let mut path = root.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
        let metadata = fs::symlink_metadata(&path).ok()?;
        if is_link(&metadata) {
            return None;
        }
    }
    fs::metadata(&path).ok()?.is_file().then_some(path)
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn load(path: &Path) -> Result<Record, String> {
    match fs::read(path) {
        Ok(data) => {
            serde_json::from_slice(&data).map_err(|e| format!("Invalid ownership record: {e}"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
        Err(error) => Err(error.to_string()),
    }
}

/// A damaged record must not block every later install and launch. Files from
/// the lost record count as the player's own, so uninstalling keeps them.
fn load_or_reset(path: &Path) -> Result<Record, String> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Record::default());
        }
        Err(error) => return Err(error.to_string()),
    };
    serde_json::from_slice(&data).or_else(|error| {
        log::warn!("Damaged downloaded-file ownership record, starting a new one: {error}");
        atomic_file::quarantine(path).map_err(|e| e.to_string())?;
        Ok(Record::default())
    })
}

fn save(path: &Path, record: &Record) -> Result<(), String> {
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let data = serde_json::to_vec(record).map_err(|e| e.to_string())?;
    atomic_file::write_private(path, &data).map_err(|e| e.to_string())
}

fn clean_downloads(record: &Record) -> Result<(), String> {
    let mut cas_roots_to_clean = BTreeSet::new();
    for (root, files) in &record.directories {
        if !root.is_absolute() || root.parent().is_none() || !root.exists() {
            continue;
        }
        if root
            .ancestors()
            .any(|path| fs::symlink_metadata(path).is_ok_and(|meta| is_link(&meta)))
        {
            continue;
        }
        let mut directories = BTreeSet::new();
        for (relative, expected) in files {
            let Some(path) = safe_file(root, relative) else {
                continue;
            };
            if Downloader::sha256_file(&path).is_ok_and(|hash| hash == *expected) {
                fs::remove_file(&path)
                    .map_err(|e| format!("Cannot remove {}: {e}", path.display()))?;
                for parent in path
                    .ancestors()
                    .skip(1)
                    .take_while(|parent| parent.starts_with(root))
                {
                    directories.insert(parent.to_path_buf());
                }
            }
        }
        for directory in directories.into_iter().rev() {
            // Nonempty directories contain retained files and must remain.
            let _ = fs::remove_dir(directory);
        }
        cas_roots_to_clean.insert(crate::cas::cas_root_for(root));
    }
    for cas_root in cas_roots_to_clean {
        if !cas_root
            .ancestors()
            .any(|path| fs::symlink_metadata(path).is_ok_and(|meta| is_link(&meta)))
        {
            let _ = crate::cas::remove_all(&cas_root);
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn uninstall() -> Result<(), String> {
    let base = directories::BaseDirs::new().ok_or("Cannot resolve app data")?;
    uninstall_from(base.data_dir())
}

pub fn uninstall_from(data_dir: &Path) -> Result<(), String> {
    let app_data = data_dir.join(if launcher_core::dev::is_dev_build() {
        "com.blockfield.launcher.dev"
    } else {
        "com.blockfield.launcher"
    });
    if app_data
        .ancestors()
        .any(|path| fs::symlink_metadata(path).is_ok_and(|meta| is_link(&meta)))
    {
        return Err("App data contains a filesystem link; cleanup refused".into());
    }
    let record_path = app_data.join(RECORD);
    // DEV builds never track download ownership, so their records cannot authorize deletion.
    if !launcher_core::dev::is_dev_build() {
        clean_downloads(&load(&record_path)?)?;
    }
    for path in [launcher_core::config::config_path(&app_data), record_path] {
        for path in [atomic_file::corrupt_path(&path), path] {
            if path.is_file() {
                fs::remove_file(path).map_err(|e| e.to_string())?;
            }
        }
    }
    let _ = fs::remove_dir(app_data);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_isolates_build_identity_and_only_production_owns_downloads() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let production = root.join("com.blockfield.launcher");
        let dev = root.join("com.blockfield.launcher.dev");
        let game = root.join("game");
        fs::create_dir(&game).unwrap();
        let game = game.canonicalize().unwrap();
        let downloaded = game.join("owned.jar");
        fs::write(&downloaded, b"production download").unwrap();
        let record = Record {
            directories: BTreeMap::from([(
                game,
                BTreeMap::from([(
                    "owned.jar".into(),
                    Downloader::sha256_file(&downloaded).unwrap(),
                )]),
            )]),
        };
        for data in [&production, &dev] {
            fs::create_dir(data).unwrap();
            fs::write(data.join("launcher-config.json"), b"production config").unwrap();
            fs::write(data.join(launcher_core::dev::CONFIG_FILE), b"dev config").unwrap();
            save(&data.join(RECORD), &record).unwrap();
        }
        uninstall_from(&root).unwrap();
        if launcher_core::dev::is_dev_build() {
            assert!(!dev.join(launcher_core::dev::CONFIG_FILE).exists());
            assert!(!dev.join(RECORD).exists());
            assert!(dev.join("launcher-config.json").is_file());
            assert_eq!(fs::read(&downloaded).unwrap(), b"production download");
            assert_eq!(
                fs::read(production.join(RECORD)).unwrap(),
                serde_json::to_vec(&record).unwrap()
            );
            assert_eq!(
                fs::read(production.join("launcher-config.json")).unwrap(),
                b"production config"
            );
        } else {
            assert!(!production.join("launcher-config.json").exists());
            assert!(!production.join(RECORD).exists());
            assert!(production.join(launcher_core::dev::CONFIG_FILE).is_file());
            assert!(!downloaded.exists());
            assert_eq!(
                fs::read(dev.join(RECORD)).unwrap(),
                serde_json::to_vec(&record).unwrap()
            );
            assert_eq!(
                fs::read(dev.join(launcher_core::dev::CONFIG_FILE)).unwrap(),
                b"dev config"
            );
        }
    }

    #[test]
    fn pack_hashes_match_published_digest_vectors() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("artifact");
        fs::write(&path, b"abc").unwrap();
        for (algorithm, digest) in [
            ("md5", "900150983cd24fb0d6963f7d28e17f72"),
            ("sha1", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            ("sha256", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            ("sha512", "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"),
        ] {
            assert!(pack_hash_matches(
                &path,
                &serde_json::json!({ "type": algorithm, "value": digest.to_uppercase() })
            ));
            assert!(!pack_hash_matches(
                &path,
                &serde_json::json!({ "type": algorithm, "value": "wrong" })
            ));
        }
        assert!(!pack_hash_matches(
            &path,
            &serde_json::json!({ "type": "unsupported", "value": "" })
        ));
        fs::remove_file(&path).unwrap();
        assert!(!pack_hash_matches(
            &path,
            &serde_json::json!({ "type": "sha256", "value": "" })
        ));
    }

    #[test]
    fn tracks_actual_writes_and_preserves_preexisting_and_modified_files() {
        if launcher_core::dev::is_dev_build() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Blockfield");
        let data = temp.path().join("app-data");
        fs::create_dir_all(root.join("mods")).unwrap();
        let manual = root.join("mods/manual.jar");
        fs::write(&manual, b"manual").unwrap();
        let automatic = root.join("automatic.jar");
        let modified = root.join("modified.jar");
        {
            let _session = begin(&data, &root).unwrap();
            write(&automatic, b"downloaded").unwrap();
            write(&modified, b"downloaded").unwrap();
            write(&manual, b"replaced by installer").unwrap();
        }
        fs::write(&modified, b"edited by player").unwrap();
        {
            let _session = begin(&data, &root).unwrap();
            write(&modified, b"repaired by installer").unwrap();
            let pack = ExternalInstall::new(&root, "").unwrap();
            let new_mod = root.join("mods/new.jar");
            let mismatch = root.join("mods/mismatch.jar");
            fs::write(&new_mod, b"pack download").unwrap();
            fs::write(&mismatch, b"manual copy during installation").unwrap();
            fs::write(root.join("packwiz.json"), serde_json::to_vec(&serde_json::json!({
                "cachedFiles": {
                    "mods/new.pw.toml": {
                        "cachedLocation": "mods/new.jar",
                        "linkedFileHash": { "type": "sha256", "value": Downloader::sha256_file(&new_mod).unwrap() }
                    },
                    "mods/manual.jar": {
                        "cachedLocation": "mods/manual.jar",
                        "hash": { "type": "sha256", "value": Downloader::sha256_file(&manual).unwrap() }
                    },
                    "mods/mismatch.jar": {
                        "cachedLocation": "mods/mismatch.jar",
                        "hash": { "type": "sha256", "value": "00".repeat(32) }
                    }
                }
            })).unwrap()).unwrap();
            pack.finish_pack();
            let java = ExternalInstall::new(&root, "java").unwrap();
            fs::create_dir_all(root.join("java/bin")).unwrap();
            fs::write(root.join("java/bin/java.exe"), b"runtime").unwrap();
            java.finish_tree(&root.join("java")).unwrap();
            write(&root.join("owned.part"), b"partial download").unwrap();
            fs::write(root.join("manual.part"), b"user data").unwrap();
            cleanup_partials(&root);
            assert!(!root.join("owned.part").exists());
            assert!(root.join("manual.part").is_file());
        }
        let record = load(&data.join(RECORD)).unwrap();
        clean_downloads(&record).unwrap();
        assert!(!automatic.exists());
        assert!(!root.join("mods/new.jar").exists());
        assert!(!root.join("java").exists());
        assert!(manual.is_file());
        assert!(modified.is_file());
        assert!(root.join("mods/mismatch.jar").is_file());
        assert!(root.join("manual.part").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn heal_keeps_index_entry_when_removal_fails() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        fs::create_dir_all(root.join("mods")).unwrap();
        let bad = root.join("mods/bad.jar");
        fs::write(&bad, b"correct-bytes!").unwrap();
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/bad.pw.toml": {
                    "cachedLocation": "mods/bad.jar",
                    "hash": { "type": "sha256", "value": Downloader::sha256_file(&bad).unwrap() }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        fs::write(&bad, b"corrupt-bytes!").unwrap();
        // Read-only parent: removal fails, the manifest stays writable.
        let mods = root.join("mods");
        fs::set_permissions(&mods, fs::Permissions::from_mode(0o555)).unwrap();
        let (removed, failed) = drop_bad_pack_files(&root, &data);
        fs::set_permissions(&mods, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(removed.is_empty());
        assert_eq!(failed, ["mods/bad.jar".to_string()]);
        // The entry must stay so the next check still fails instead of
        // reporting success with the damaged file on disk.
        assert!(bad.is_file());
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("packwiz.json")).unwrap()).unwrap();
        assert!(index["cachedFiles"]
            .as_object()
            .unwrap()
            .values()
            .any(|file| file["cachedLocation"] == "mods/bad.jar"));
        assert!(!pack_files_valid(&root, &data));
    }

    #[test]
    fn heal_removes_bad_files_and_drops_their_index_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        let good = root.join("mods/good.jar");
        let bad = root.join("mods/bad.jar");
        let config = root.join("config/edited.yaml");
        fs::write(&good, b"correct-bytes!").unwrap();
        fs::write(&bad, b"correct-bytes!").unwrap();
        fs::write(&config, b"installed-defaults").unwrap();
        let entry = |path: &Path| {
            serde_json::json!({
                "cachedLocation": path.strip_prefix(&root).unwrap().to_str().unwrap().replace('\\', "/"),
                "hash": { "type": "sha256", "value": Downloader::sha256_file(path).unwrap() }
            })
        };
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/good.pw.toml": entry(&good),
                "mods/bad.pw.toml": entry(&bad),
                "config/edited.pw.toml": entry(&config),
            }}))
            .unwrap(),
        )
        .unwrap();
        // Same-size corruption plus a game-mutable edit: only the mod is bad.
        fs::write(&bad, b"corrupt-bytes!").unwrap();
        fs::write(&config, b"rewritten-by-mod").unwrap();
        let (removed, failed) = drop_bad_pack_files(&root, &data);
        assert!(failed.is_empty());
        assert_eq!(removed, ["mods/bad.jar".to_string()]);
        assert!(!bad.exists());
        assert!(good.is_file());
        assert_eq!(fs::read(&config).unwrap(), b"rewritten-by-mod");
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("packwiz.json")).unwrap()).unwrap();
        let files = index["cachedFiles"].as_object().unwrap();
        assert!(!files
            .values()
            .any(|file| file["cachedLocation"] == "mods/bad.jar"));
        assert_eq!(files.len(), 2);
        // With the bad entry gone the check passes on the surviving files.
        assert!(pack_files_valid(&root, &data));
    }

    #[test]
    fn heal_keeps_index_entry_when_directory_blocks_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        fs::create_dir_all(root.join("mods/bad.jar")).unwrap();
        fs::write(root.join("mods/blocker.txt"), b"blocker").unwrap();
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/bad.pw.toml": {
                    "cachedLocation": "mods/bad.jar",
                    "hash": { "type": "sha256", "value": Downloader::sha256_file(&root.join("mods/blocker.txt")).unwrap() }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        assert!(!pack_files_valid(&root, &data));
        let (removed, failed) = drop_bad_pack_files(&root, &data);
        assert!(removed.is_empty());
        assert_eq!(failed, ["mods/bad.jar".to_string()]);
        // The directory cannot be removed here: the entry must stay so the
        // next check still fails instead of forgetting the blocked file.
        assert!(root.join("mods/bad.jar").is_dir());
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("packwiz.json")).unwrap()).unwrap();
        assert!(index["cachedFiles"]
            .as_object()
            .unwrap()
            .values()
            .any(|file| file["cachedLocation"] == "mods/bad.jar"));
        assert!(!pack_files_valid(&root, &data));
    }

    #[cfg(unix)]
    #[test]
    fn heal_keeps_index_entry_when_symlink_blocks_file() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        fs::create_dir_all(root.join("mods")).unwrap();
        let target = root.join("mods/real.jar");
        fs::write(&target, b"target-bytes!").unwrap();
        symlink(&target, root.join("mods/bad.jar")).unwrap();
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/bad.pw.toml": {
                    "cachedLocation": "mods/bad.jar",
                    "hash": { "type": "sha256", "value": Downloader::sha256_file(&target).unwrap() }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        assert!(!pack_files_valid(&root, &data));
        let (removed, failed) = drop_bad_pack_files(&root, &data);
        assert!(removed.is_empty());
        assert_eq!(failed, ["mods/bad.jar".to_string()]);
        // Never delete or follow the link: it stays, the target is intact,
        // the entry stays so the next check still fails.
        assert!(fs::symlink_metadata(root.join("mods/bad.jar"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"target-bytes!");
        assert!(index_keeps(&root, "mods/bad.jar"));
        assert!(!pack_files_valid(&root, &data));
    }

    #[cfg(unix)]
    #[test]
    fn heal_keeps_index_entry_when_parent_is_symlink() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        let real_mods = temp.path().join("real-mods");
        fs::create_dir_all(&real_mods).unwrap();
        fs::write(real_mods.join("bad.jar"), b"blocked-bytes").unwrap();
        fs::create_dir_all(&root).unwrap();
        symlink(&real_mods, root.join("mods")).unwrap();
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/bad.pw.toml": {
                    "cachedLocation": "mods/bad.jar",
                    "hash": { "type": "sha256", "value": "00".repeat(32) }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        assert!(!pack_files_valid(&root, &data));
        let (removed, failed) = drop_bad_pack_files(&root, &data);
        assert!(removed.is_empty());
        assert_eq!(failed, ["mods/bad.jar".to_string()]);
        assert!(fs::symlink_metadata(root.join("mods"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(index_keeps(&root, "mods/bad.jar"));
        assert!(!pack_files_valid(&root, &data));
    }

    #[cfg(unix)]
    #[test]
    fn heal_keeps_index_entry_when_parent_is_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("mods"), b"not-a-directory").unwrap();
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/bad.pw.toml": {
                    "cachedLocation": "mods/bad.jar",
                    "hash": { "type": "sha256", "value": "00".repeat(32) }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        assert!(!pack_files_valid(&root, &data));
        let (removed, failed) = drop_bad_pack_files(&root, &data);
        assert!(removed.is_empty());
        assert_eq!(failed, ["mods/bad.jar".to_string()]);
        assert_eq!(fs::read(root.join("mods")).unwrap(), b"not-a-directory");
        assert!(index_keeps(&root, "mods/bad.jar"));
        assert!(!pack_files_valid(&root, &data));
    }

    #[cfg(test)]
    #[cfg(unix)]
    fn index_keeps(root: &Path, location: &str) -> bool {
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("packwiz.json")).unwrap()).unwrap();
        index["cachedFiles"]
            .as_object()
            .unwrap()
            .values()
            .any(|file| file["cachedLocation"] == location)
    }

    #[test]
    fn game_mutable_files_are_not_hash_checked() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        let good = root.join("mods/mod.jar");
        let options = root.join("options.txt");
        let config = root.join("config/kiwi-client.yaml");
        fs::write(&good, b"correct-bytes!").unwrap();
        fs::write(&options, b"installed-defaults").unwrap();
        fs::write(&config, b"default-keys: 1\n").unwrap();
        fs::create_dir_all(root.join("tacz")).unwrap();
        let gun = root.join("tacz/gun.json");
        fs::write(&gun, b"{\"damage\": 5}").unwrap();
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/mod.pw.toml": {
                    "cachedLocation": "mods/mod.jar",
                    "hash": {
                        "type": "sha256",
                        "value": Downloader::sha256_file(&good).unwrap()
                    }
                },
                "options.pw.toml": {
                    "cachedLocation": "options.txt",
                    "hash": {
                        "type": "sha256",
                        "value": Downloader::sha256_file(&options).unwrap()
                    }
                },
                "tacz/gun.pw.toml": {
                    "cachedLocation": "tacz/gun.json",
                    "hash": {
                        "type": "sha256",
                        "value": Downloader::sha256_file(&gun).unwrap()
                    }
                },
                "config/kiwi-client.pw.toml": {
                    "cachedLocation": "config/kiwi-client.yaml",
                    "hash": {
                        "type": "sha256",
                        "value": Downloader::sha256_file(&config).unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        // Mods rewrite their configs at game start: not a corrupt pack.
        fs::write(&options, b"player-settings!").unwrap();
        fs::write(&config, b"default-keys: 1\ngained-keys: 2\n").unwrap();
        assert!(pack_files_valid(&root, &data));
        // Pinned data outside config/ is still checked, whatever its type.
        fs::write(&gun, b"{\"damage\": 9}").unwrap();
        // Same size within one mtime tick would hit the stat cache: move the
        // mtime so the edit is seen, as a real edit later in time would be.
        std::fs::File::options()
            .write(true)
            .open(&gun)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        assert!(!pack_files_valid(&root, &data));
        fs::write(&gun, b"{\"damage\": 5}").unwrap();
        assert!(pack_files_valid(&root, &data));
        // A corrupted mod archive still fails the check.
        fs::write(&good, b"corrupt-bytes!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&good)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        assert!(!pack_files_valid(&root, &data));
        // A healed archive passes again, a missing one fails.
        fs::write(&good, b"correct-bytes!").unwrap();
        assert!(pack_files_valid(&root, &data));
        fs::remove_file(&good).unwrap();
        assert!(!pack_files_valid(&root, &data));
    }

    #[test]
    fn same_size_corrupted_mod_fails_pack_check_until_healed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app-data");
        fs::create_dir_all(root.join("mods")).unwrap();
        let good = root.join("mods/mod.jar");
        fs::write(&good, b"correct-bytes!").unwrap();
        fs::write(
            root.join("packwiz.json"),
            serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                "mods/mod.pw.toml": {
                    "cachedLocation": "mods/mod.jar",
                    "hash": {
                        "type": "sha256",
                        "value": Downloader::sha256_file(&good).unwrap()
                    }
                }
            }}))
            .unwrap(),
        )
        .unwrap();
        assert!(pack_files_valid(&root, &data));
        // Same byte size, different bytes: no size probe can catch this.
        fs::write(&good, b"corrupt-bytes!").unwrap();
        // Real corruption lands long after install; pin a distinct mtime so this
        // stays deterministic where filesystem timestamp granularity is coarse.
        std::fs::File::options()
            .write(true)
            .open(&good)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        assert!(!pack_files_valid(&root, &data));
        // The installer rewrites the file: the next launch check passes again.
        fs::write(&good, b"correct-bytes!").unwrap();
        assert!(pack_files_valid(&root, &data));
        // A fresh dir with no installer cache is never "valid".
        assert!(!pack_files_valid(&temp.path().join("empty"), &data));
    }

    #[test]
    fn cleanup_removes_only_unchanged_recorded_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Blockfield");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::create_dir_all(root.join("saves/world")).unwrap();
        let root = root.canonicalize().unwrap();
        let downloaded = root.join("mods/downloaded.jar");
        let modified = root.join("mods/modified.jar");
        let manual = root.join("mods/manual.jar");
        fs::write(&downloaded, b"automatic").unwrap();
        fs::write(&modified, b"automatic").unwrap();
        fs::write(&manual, b"manual").unwrap();
        fs::write(root.join("saves/world/level.dat"), b"world").unwrap();
        let mut files = BTreeMap::from([
            (
                "mods/downloaded.jar".into(),
                Downloader::sha256_file(&downloaded).unwrap(),
            ),
            (
                "mods/modified.jar".into(),
                Downloader::sha256_file(&modified).unwrap(),
            ),
        ]);
        let outside = temp.path().join("personal.txt");
        fs::write(&outside, b"personal").unwrap();
        files.insert(
            "../personal.txt".into(),
            Downloader::sha256_file(&outside).unwrap(),
        );
        fs::write(&modified, b"manual changes").unwrap();
        let record = Record {
            directories: BTreeMap::from([(root.clone(), files)]),
        };
        clean_downloads(&record).unwrap();
        clean_downloads(&record).unwrap();
        assert!(!downloaded.exists());
        for path in [
            modified,
            manual,
            outside,
            root.join("saves/world/level.dat"),
        ] {
            assert!(path.is_file(), "{}", path.display());
        }
    }

    #[test]
    fn rejects_unsafe_relative_paths_and_corrupt_records() {
        for path in [
            "",
            "../file",
            "/file",
            "a/../file",
            "a//file",
            "C:/file",
            "a\\file",
            "file:stream",
        ] {
            assert!(!valid_relative(path), "{path}");
        }
        assert!(valid_relative("mods/example.jar"));
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(RECORD), b"invalid json").unwrap();
        assert!(load(&temp.path().join(RECORD)).is_err());
    }

    #[test]
    fn damaged_record_does_not_block_tracking() {
        if launcher_core::dev::is_dev_build() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Blockfield");
        let data = temp.path().join("app-data");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        let earlier = root.join("earlier.jar");
        fs::write(&earlier, b"downloaded before the damage").unwrap();
        let path = data.join(RECORD);
        fs::write(&path, b"{\"directories\":{").unwrap();

        let session = begin(&data, &root).unwrap();
        write(&root.join("new.jar"), b"downloaded").unwrap();
        drop(session);

        assert_eq!(
            fs::read(atomic_file::corrupt_path(&path)).unwrap(),
            b"{\"directories\":{"
        );
        let record = load(&path).unwrap();
        let files = &record.directories[&root.canonicalize().unwrap()];
        assert_eq!(files.keys().collect::<Vec<_>>(), ["new.jar"]);
        clean_downloads(&record).unwrap();
        assert!(earlier.is_file());
        assert!(!root.join("new.jar").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_never_follows_links() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Blockfield");
        let outside = temp.path().join("personal");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let root = root.canonicalize().unwrap();
        let file = outside.join("keep.txt");
        fs::write(&file, b"keep").unwrap();
        symlink(&outside, root.join("mods")).unwrap();
        let record = Record {
            directories: BTreeMap::from([(
                root.clone(),
                BTreeMap::from([(
                    "mods/keep.txt".into(),
                    Downloader::sha256_file(&file).unwrap(),
                )]),
            )]),
        };
        clean_downloads(&record).unwrap();
        assert!(file.is_file());
        assert!(root
            .join("mods")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn pack_cache_stays_incremental_when_one_mod_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let data = temp.path().join("app");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::create_dir_all(&data).unwrap();
        let keep = root.join("mods/keep.jar");
        let swap = root.join("mods/swap.jar");
        fs::write(&keep, b"untouched-mod-v1").unwrap();
        fs::write(&swap, b"updated-mod-v1").unwrap();
        let keep_hash = Downloader::sha256_file(&keep).unwrap();
        let swap_v1_hash = Downloader::sha256_file(&swap).unwrap();

        let write_packwiz = |swap_hash: &str| {
            fs::write(
                root.join("packwiz.json"),
                serde_json::to_vec(&serde_json::json!({ "cachedFiles": {
                    "keep": {
                        "cachedLocation": "mods/keep.jar",
                        "hash": { "type": "sha256", "value": keep_hash }
                    },
                    "swap": {
                        "cachedLocation": "mods/swap.jar",
                        "hash": { "type": "sha256", "value": swap_hash }
                    },
                }}))
                .unwrap(),
            )
            .unwrap();
        };

        write_packwiz(&swap_v1_hash);
        assert!(pack_files_valid(&root, &data));

        let canon_root = root.canonicalize().unwrap();
        let cache_file = data.join(PACK_HASH_CACHE);
        let initial_cache: PackHashCache =
            serde_json::from_slice(&fs::read(&cache_file).unwrap()).unwrap();
        assert_eq!(
            initial_cache.dirs[&canon_root].files["mods/keep.jar"].hash_value, keep_hash,
            "cache stores per-entry hash for incremental reuse"
        );

        // Update one mod in packwiz.json while keep.jar is untouched.
        fs::write(&swap, b"updated-mod-v2!").unwrap();
        let swap_v2_hash = Downloader::sha256_file(&swap).unwrap();
        write_packwiz(&swap_v2_hash);
        assert!(pack_files_valid(&root, &data));

        let updated_cache: PackHashCache =
            serde_json::from_slice(&fs::read(&cache_file).unwrap()).unwrap();
        assert_eq!(
            updated_cache.dirs[&canon_root].files["mods/keep.jar"].hash_value,
            keep_hash
        );
        assert_eq!(
            updated_cache.dirs[&canon_root].files["mods/swap.jar"].hash_value,
            swap_v2_hash
        );

        // Corrupting either mod with a distinct mtime still fails validation.
        fs::write(&keep, b"corrupted-mod-v1").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&keep)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        assert!(!pack_files_valid(&root, &data));
    }
}
