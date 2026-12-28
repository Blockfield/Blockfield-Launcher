//! Shared content-addressed store (CAS) for immutable launcher artifacts.
//!
//! Layout: `<cas_root>/sha256/<ab>/<sha256>` (2-char fanout).
//! - Immutable artifacts (mod JARs, `tacz/`, shaders, Mojang assets/libraries/client, Java files)
//!   are materialized via `hard_link` when on the same filesystem, falling back to a regular copy.
//! - Mutable files (`config/*`, `options.txt`, `servers.dat`, `preserve = true`) MUST use
//!   [`materialize_mutable`] so edits in one profile never mutate the cache or another profile.
//! - LRU GC deletes only unreferenced objects (on Unix also checking `nlink <= 1` so objects
//!   hardlinked into another profile are never evicted) beyond [`DEFAULT_MAX_ORPHAN_BYTES`].

use crate::download::Downloader;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

fn cas_stage_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".cas-stage");
    PathBuf::from(name)
}

fn object_temp_path(object: &Path, kind: &str) -> PathBuf {
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    object.with_extension(format!("{kind}-{}-{seq}", std::process::id()))
}

/// Process id in the name of an object copy that was never renamed into place.
fn object_temp_owner(name: &str, is_sha1: bool) -> Option<u32> {
    let (hash, suffix) = name.split_once('.')?;
    let valid = if is_sha1 {
        valid_sha1_hex(hash)
    } else {
        valid_sha256_hex(hash)
    };
    let owner = suffix
        .strip_prefix("tmp-")
        .or_else(|| suffix.strip_prefix("ingest-"))?;
    valid.then(|| owner.split_once('-')?.0.parse().ok())?
}

fn verify_object_file(path: &Path, expected: &str, is_sha1: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    if is_sha1 {
        Downloader::sha1_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(expected))
    } else {
        Downloader::sha256_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(expected))
    }
}

/// Keep up to 2 GiB of unreferenced objects in CAS for fast rollbacks and reinstalls.
pub const DEFAULT_MAX_ORPHAN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Default shared CAS directory on the same volume as `game_dir`:
/// `<parent>/BlockField-Cache` (stripping `-Workshop` / `-Dev` suffix conventions when shared).
/// Overridable with `BLOCKFIELD_CAS_DIR` for tests and benchmarks.
pub fn cas_root_for(game_dir: &Path) -> PathBuf {
    if let Ok(override_dir) = std::env::var("BLOCKFIELD_CAS_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let parent = game_dir.parent().unwrap_or(game_dir);
    let name = game_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("BlockField");
    let cache_name = if name.ends_with("-Dev") || name.ends_with("-Dev-Workshop") {
        "BlockField-Dev-Cache"
    } else {
        "BlockField-Cache"
    };
    parent.join(cache_name)
}

fn valid_sha256_hex(sha256: &str) -> bool {
    sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_sha1_hex(sha1: &str) -> bool {
    sha1.len() == 40 && sha1.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn object_path(cas_root: &Path, sha256: &str) -> Option<PathBuf> {
    if !valid_sha256_hex(sha256) {
        return None;
    }
    let lower = sha256.to_ascii_lowercase();
    Some(cas_root.join("sha256").join(&lower[..2]).join(&lower))
}

pub fn sha1_object_path(cas_root: &Path, sha1: &str) -> Option<PathBuf> {
    if !valid_sha1_hex(sha1) {
        return None;
    }
    let lower = sha1.to_ascii_lowercase();
    Some(cas_root.join("sha1").join(&lower[..2]).join(&lower))
}

pub fn has_sha1_object(cas_root: &Path, sha1: &str, expected_size: u64) -> bool {
    let Some(path) = sha1_object_path(cas_root, sha1) else {
        return false;
    };
    fs::symlink_metadata(&path).is_ok_and(|meta| {
        meta.is_file()
            && !meta.file_type().is_symlink()
            && (expected_size == 0 || meta.len() == expected_size)
    })
}

pub fn verify_or_evict_sha1(cas_root: &Path, sha1: &str) -> bool {
    let Some(path) = sha1_object_path(cas_root, sha1) else {
        return false;
    };
    if verify_object_file(&path, sha1, true) {
        true
    } else {
        let _ = fs::remove_file(&path);
        false
    }
}

/// Best-effort ingest of an already-activated verified SHA-1 runtime artifact into CAS,
/// leaving `source` untouched.
pub fn ingest_sha1_existing(cas_root: &Path, source: &Path, sha1: &str) -> io::Result<PathBuf> {
    let dest = sha1_object_path(cas_root, sha1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid sha1"))?;
    ingest_existing_at(source, &dest, sha1, true)
}

pub fn materialize_sha1_immutable(
    cas_root: &Path,
    sha1: &str,
    dest: &Path,
    sha256_for_tracking: Option<&str>,
) -> io::Result<bool> {
    let Some(obj) = sha1_object_path(cas_root, sha1) else {
        return Ok(false);
    };
    let Ok(meta) = fs::symlink_metadata(&obj) else {
        return Ok(false);
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Ok(false);
    }
    if let Some(parent) = dest.parent() {
        if !parent.is_dir() {
            fs::create_dir_all(parent)?;
        }
    }
    let stage = cas_stage_path(dest);
    let _ = fs::remove_file(&stage);
    let linked = fs::hard_link(&obj, &stage).is_ok();
    if !linked {
        if let Err(err) = fs::copy(&obj, &stage) {
            let _ = fs::remove_file(&stage);
            return Err(err);
        }
    }
    crate::download::activate_partial_with_sha256(&stage, dest, sha256_for_tracking)?;
    Ok(true)
}

fn store_partial_at(
    partial: &Path,
    dest: &Path,
    expected_hash: &str,
    is_sha1: bool,
) -> io::Result<PathBuf> {
    if let Some(parent) = dest.parent() {
        if !parent.is_dir() {
            fs::create_dir_all(parent)?;
        }
    }
    if dest.exists() || fs::symlink_metadata(dest).is_ok() {
        if verify_object_file(dest, expected_hash, is_sha1) {
            let _ = fs::remove_file(partial);
            return Ok(dest.to_path_buf());
        }
        let _ = fs::remove_file(dest);
    }
    match fs::rename(partial, dest) {
        Ok(()) => Ok(dest.to_path_buf()),
        Err(rename_err) => {
            if verify_object_file(dest, expected_hash, is_sha1) {
                let _ = fs::remove_file(partial);
                return Ok(dest.to_path_buf());
            }
            let _ = fs::remove_file(dest);
            let tmp = object_temp_path(dest, "tmp");
            if let Err(copy_err) = fs::copy(partial, &tmp) {
                let _ = fs::remove_file(&tmp);
                return Err(io::Error::new(
                    copy_err.kind(),
                    format!("CAS store failed (rename: {rename_err}; copy: {copy_err})"),
                ));
            }
            if let Err(err) = fs::rename(&tmp, dest) {
                let _ = fs::remove_file(&tmp);
                if verify_object_file(dest, expected_hash, is_sha1) {
                    let _ = fs::remove_file(partial);
                    return Ok(dest.to_path_buf());
                }
                return Err(err);
            }
            let _ = fs::remove_file(partial);
            Ok(dest.to_path_buf())
        }
    }
}

/// Fast existence + expected-size probe (when `expected_size > 0`).
pub fn has_object(cas_root: &Path, sha256: &str, expected_size: u64) -> bool {
    let Some(path) = object_path(cas_root, sha256) else {
        return false;
    };
    fs::symlink_metadata(&path).is_ok_and(|meta| {
        meta.is_file()
            && !meta.file_type().is_symlink()
            && (expected_size == 0 || meta.len() == expected_size)
    })
}

/// Full cryptographic verification of a CAS object; evicts it if corrupt.
pub fn verify_or_evict(cas_root: &Path, sha256: &str) -> bool {
    let Some(path) = object_path(cas_root, sha256) else {
        return false;
    };
    if verify_object_file(&path, sha256, false) {
        true
    } else {
        let _ = fs::remove_file(&path);
        false
    }
}

/// Atomically store an already-verified temporary/partial file into CAS.
/// On success `partial` is moved (or removed if an identical valid object already exists).
pub fn put_from_partial(cas_root: &Path, partial: &Path, sha256: &str) -> io::Result<PathBuf> {
    let dest = object_path(cas_root, sha256)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid sha256"))?;
    store_partial_at(partial, &dest, sha256, false)
}

/// Store an existing verified file into CAS by hardlinking (or copying if cross-device),
/// leaving `source` untouched.
pub fn ingest_existing(cas_root: &Path, source: &Path, sha256: &str) -> io::Result<PathBuf> {
    let dest = object_path(cas_root, sha256)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid sha256"))?;
    ingest_existing_at(source, &dest, sha256, false)
}

fn ingest_existing_at(
    source: &Path,
    dest: &Path,
    expected_hash: &str,
    is_sha1: bool,
) -> io::Result<PathBuf> {
    if dest.exists() || fs::symlink_metadata(dest).is_ok() {
        if verify_object_file(dest, expected_hash, is_sha1) {
            return Ok(dest.to_path_buf());
        }
        let _ = fs::remove_file(dest);
    }
    if let Some(parent) = dest.parent() {
        if !parent.is_dir() {
            fs::create_dir_all(parent)?;
        }
    }
    if fs::hard_link(source, dest).is_ok() {
        return Ok(dest.to_path_buf());
    }
    if verify_object_file(dest, expected_hash, is_sha1) {
        return Ok(dest.to_path_buf());
    }
    let _ = fs::remove_file(dest);
    let tmp = object_temp_path(dest, "ingest");
    if let Err(err) = fs::copy(source, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        if verify_object_file(dest, expected_hash, is_sha1) {
            return Ok(dest.to_path_buf());
        }
        return Err(err);
    }
    Ok(dest.to_path_buf())
}

/// Materialize an immutable CAS object at `dest` via hardlink (falling back to copy
/// across volumes/filesystems). Returns `Ok(false)` if the object is absent from CAS.
pub fn materialize_immutable(cas_root: &Path, sha256: &str, dest: &Path) -> io::Result<bool> {
    materialize_inner(cas_root, sha256, dest, true)
}

/// Materialize a mutable file (`config/*`, `preserve = true`, etc.) by **always copying**
/// so edits never leak into CAS or other profiles.
pub fn materialize_mutable(cas_root: &Path, sha256: &str, dest: &Path) -> io::Result<bool> {
    materialize_inner(cas_root, sha256, dest, false)
}

fn materialize_inner(
    cas_root: &Path,
    sha256: &str,
    dest: &Path,
    allow_hardlink: bool,
) -> io::Result<bool> {
    let Some(obj) = object_path(cas_root, sha256) else {
        return Ok(false);
    };
    let Ok(meta) = fs::symlink_metadata(&obj) else {
        return Ok(false);
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Ok(false);
    }
    if let Some(parent) = dest.parent() {
        if !parent.is_dir() {
            fs::create_dir_all(parent)?;
        }
    }
    let stage = cas_stage_path(dest);
    let _ = fs::remove_file(&stage);
    let linked = allow_hardlink && fs::hard_link(&obj, &stage).is_ok();
    if !linked {
        if let Err(err) = fs::copy(&obj, &stage) {
            let _ = fs::remove_file(&stage);
            return Err(err);
        }
    }
    crate::download::activate_partial_with_sha256(&stage, dest, Some(sha256))?;
    Ok(true)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GcStats {
    pub removed_files: usize,
    pub freed_bytes: u64,
    pub kept_orphan_bytes: u64,
}

#[cfg(unix)]
fn is_hardlinked_elsewhere(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1
}

#[cfg(not(unix))]
fn is_hardlinked_elsewhere(_meta: &fs::Metadata) -> bool {
    false
}

fn last_used_ns(meta: &fs::Metadata) -> u128 {
    [meta.accessed(), meta.modified()]
        .into_iter()
        .flatten()
        .filter_map(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|age| age.as_nanos())
        .max()
        .unwrap_or(0)
}

/// Prune unreferenced CAS objects oldest-first (LRU) until total orphan bytes <= `max_orphan_bytes`.
/// Objects listed in `referenced` or hardlinked into any profile (`nlink > 1` on Unix) are always kept.
pub fn gc_unreferenced(
    cas_root: &Path,
    referenced: &HashSet<String>,
    max_orphan_bytes: u64,
) -> GcStats {
    let mut orphans: Vec<(u128, u64, PathBuf)> = Vec::new();
    for (subdir, is_sha1) in [("sha256", false), ("sha1", true)] {
        let store_dir = cas_root.join(subdir);
        let Ok(buckets) = fs::read_dir(&store_dir) else {
            continue;
        };
        for bucket in buckets.flatten() {
            let bucket_path = bucket.path();
            if !fs::symlink_metadata(&bucket_path)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                continue;
            }
            let Ok(entries) = fs::read_dir(&bucket_path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
                    continue;
                };
                let valid_name = if is_sha1 {
                    valid_sha1_hex(&name)
                } else {
                    valid_sha256_hex(&name)
                };
                if !valid_name {
                    if object_temp_owner(&name, is_sha1)
                        .is_some_and(|owner| owner != std::process::id())
                    {
                        let _ = fs::remove_file(&path);
                    }
                    continue;
                }
                if referenced.contains(&name) {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_file() || meta.file_type().is_symlink() {
                    continue;
                }
                if is_hardlinked_elsewhere(&meta) {
                    continue;
                }
                orphans.push((last_used_ns(&meta), meta.len(), path));
            }
        }
    }
    let total_orphan: u64 = orphans.iter().map(|(_, sz, _)| *sz).sum();
    if total_orphan <= max_orphan_bytes {
        return GcStats {
            removed_files: 0,
            freed_bytes: 0,
            kept_orphan_bytes: total_orphan,
        };
    }
    orphans.sort_by_key(|(last_used, _, _)| *last_used);
    let mut remaining = total_orphan;
    let mut stats = GcStats::default();
    for (_, size, path) in orphans {
        if remaining <= max_orphan_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            remaining = remaining.saturating_sub(size);
            stats.removed_files += 1;
            stats.freed_bytes += size;
        }
    }
    stats.kept_orphan_bytes = remaining;
    stats
}

/// Remove only launcher-owned CAS objects (`sha256/<2-hex>/<64-hex>` and `sha1/<2-hex>/<40-hex>`)
/// and prune empty CAS directories, leaving any unrelated files or symlinked directories untouched.
pub fn remove_all(cas_root: &Path) -> io::Result<()> {
    let Ok(root_meta) = fs::symlink_metadata(cas_root) else {
        return Ok(());
    };
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Ok(());
    }
    for (subdir, is_sha1) in [("sha256", false), ("sha1", true)] {
        let store_dir = cas_root.join(subdir);
        if !fs::symlink_metadata(&store_dir)
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        {
            continue;
        }
        if let Ok(buckets) = fs::read_dir(&store_dir) {
            for bucket in buckets.flatten() {
                let bucket_path = bucket.path();
                let Some(bname) = bucket.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if bname.len() != 2 || !bname.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                if !fs::symlink_metadata(&bucket_path)
                    .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                {
                    continue;
                }
                if let Ok(entries) = fs::read_dir(&bucket_path) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                            continue;
                        };
                        let valid_name = if is_sha1 {
                            valid_sha1_hex(&name)
                        } else {
                            valid_sha256_hex(&name)
                        };
                        if !valid_name && object_temp_owner(&name, is_sha1).is_none() {
                            continue;
                        }
                        if fs::symlink_metadata(&path)
                            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
                        {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
                let _ = fs::remove_dir(&bucket_path);
            }
        }
        let _ = fs::remove_dir(&store_dir);
    }
    let _ = fs::remove_dir(cas_root);
    Ok(())
}

/// Marks a CAS object as used so LRU GC keeps it. Only the access time changes: the object
/// shares its modification time with the hardlinks in every profile, and a new one there
/// makes them re-hash the file.
pub fn touch(cas_root: &Path, sha256: &str) {
    let Some(path) = object_path(cas_root, sha256) else {
        return;
    };
    if let Ok(file) = fs::OpenOptions::new().write(true).open(&path) {
        let _ = file.set_times(fs::FileTimes::new().set_accessed(SystemTime::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_materialize_and_mutable_copy_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("cas");
        let part = tmp.path().join("mod.jar.part");
        fs::write(&part, b"immutable-payload").unwrap();
        let sha = Downloader::sha256_file(&part).unwrap();

        put_from_partial(&cas, &part, &sha).unwrap();
        assert!(!part.exists());
        assert!(has_object(&cas, &sha, 17));
        assert!(verify_or_evict(&cas, &sha));

        let dest_imm = tmp.path().join("game/mods/a.jar");
        assert!(materialize_immutable(&cas, &sha, &dest_imm).unwrap());
        assert_eq!(fs::read(&dest_imm).unwrap(), b"immutable-payload");

        // Mutable materialization MUST copy, never hardlink.
        let dest_mut = tmp.path().join("game/config/user.toml");
        assert!(materialize_mutable(&cas, &sha, &dest_mut).unwrap());
        fs::write(&dest_mut, b"edited-by-player").unwrap();
        assert_eq!(
            fs::read(object_path(&cas, &sha).unwrap()).unwrap(),
            b"immutable-payload"
        );
    }

    #[test]
    fn gc_keeps_referenced_and_hardlinked_objects_and_evicts_oldest_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("cas");

        let mut shas = Vec::new();
        for (i, content) in [b"aaaa1111".as_slice(), b"bbbb2222", b"cccc3333"]
            .into_iter()
            .enumerate()
        {
            let p = tmp.path().join(format!("p{i}.part"));
            fs::write(&p, content).unwrap();
            let sha = Downloader::sha256_file(&p).unwrap();
            let obj = put_from_partial(&cas, &p, &sha).unwrap();
            let ts = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + i as u64 * 100);
            let _ = fs::OpenOptions::new()
                .write(true)
                .open(&obj)
                .and_then(|f| f.set_times(fs::FileTimes::new().set_accessed(ts).set_modified(ts)));
            shas.push(sha);
        }

        // Reference object #2; leave #0 (oldest) and #1 as orphans; cap orphan budget to 8 bytes.
        let referenced = HashSet::from([shas[2].clone()]);
        let stats = gc_unreferenced(&cas, &referenced, 8);
        assert_eq!(stats.removed_files, 1);
        assert_eq!(stats.freed_bytes, 8);
        assert!(!has_object(&cas, &shas[0], 0));
        assert!(has_object(&cas, &shas[1], 8));
        assert!(has_object(&cas, &shas[2], 8));
    }

    #[test]
    fn cas_root_shares_directory_between_game_and_workshop() {
        let root = Path::new("/tmp/test-blockfield-cas-root");
        let game = root.join("BlockField");
        let ws = root.join("BlockField-Workshop");
        if std::env::var("BLOCKFIELD_CAS_DIR").is_err() {
            assert_eq!(cas_root_for(&game), root.join("BlockField-Cache"));
            assert_eq!(cas_root_for(&ws), root.join("BlockField-Cache"));
        }
    }

    #[test]
    fn put_from_partial_replaces_corrupt_existing_and_remove_all_keeps_unrelated_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("cas");
        let part = tmp.path().join("good.part");
        fs::write(&part, b"good-verified-bytes").unwrap();
        let sha = Downloader::sha256_file(&part).unwrap();

        // Plant a corrupt CAS object at the target key.
        let obj = object_path(&cas, &sha).unwrap();
        fs::create_dir_all(obj.parent().unwrap()).unwrap();
        fs::write(&obj, b"corrupt-wrong-bytes").unwrap();

        // Storing the verified partial MUST replace the corrupt object instead of discarding partial.
        put_from_partial(&cas, &part, &sha).unwrap();
        assert_eq!(fs::read(&obj).unwrap(), b"good-verified-bytes");
        assert!(verify_or_evict(&cas, &sha));

        // Unrelated user files inside an overridden CAS directory must survive remove_all().
        let unrelated = cas.join("keep-me.txt");
        fs::write(&unrelated, b"user-data").unwrap();
        remove_all(&cas).unwrap();
        assert!(!obj.exists());
        assert_eq!(fs::read(&unrelated).unwrap(), b"user-data");
    }

    fn stored_object(root: &Path, content: &[u8]) -> (PathBuf, String) {
        let cas = root.join("cas");
        let part = root.join("object.part");
        fs::write(&part, content).unwrap();
        let sha = Downloader::sha256_file(&part).unwrap();
        put_from_partial(&cas, &part, &sha).unwrap();
        (cas, sha)
    }

    #[test]
    fn a_hit_keeps_the_object_warm_without_changing_its_modification_time() {
        let tmp = tempfile::tempdir().unwrap();
        let (cas, sha) = stored_object(tmp.path(), b"shared");
        let object = object_path(&cas, &sha).unwrap();
        let old = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&object)
            .unwrap()
            .set_times(fs::FileTimes::new().set_accessed(old).set_modified(old))
            .unwrap();

        touch(&cas, &sha);

        let meta = fs::metadata(&object).unwrap();
        assert_eq!(meta.modified().unwrap(), old);
        assert!(last_used_ns(&meta) > old.duration_since(UNIX_EPOCH).unwrap().as_nanos());
    }

    #[test]
    fn abandoned_object_copies_are_removed_and_running_ones_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let (cas, sha) = stored_object(tmp.path(), b"object");
        let object = object_path(&cas, &sha).unwrap();
        let own = object_temp_path(&object, "tmp");
        let foreign = std::process::id() + 1;
        let abandoned = [
            object.with_extension(format!("tmp-{foreign}-0")),
            object.with_extension(format!("ingest-{foreign}-7")),
        ];
        let unrelated = object.with_extension("txt");
        for path in abandoned.iter().chain([&own, &unrelated]) {
            fs::write(path, b"partial").unwrap();
        }

        gc_unreferenced(&cas, &HashSet::new(), DEFAULT_MAX_ORPHAN_BYTES);

        assert!(abandoned.iter().all(|path| !path.exists()));
        assert!(object.exists() && own.exists() && unrelated.exists());

        remove_all(&cas).unwrap();
        assert!(!own.exists() && !object.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn an_interrupted_copy_into_a_profile_is_reused_by_the_next_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (cas, sha) = stored_object(tmp.path(), b"object");
        let mods = tmp.path().join("game/mods");
        let dest = mods.join("a.jar");
        fs::create_dir_all(&mods).unwrap();
        fs::write(cas_stage_path(&dest), b"half").unwrap();

        assert!(materialize_immutable(&cas, &sha, &dest).unwrap());

        assert_eq!(fs::read(&dest).unwrap(), b"object");
        assert_eq!(fs::read_dir(&mods).unwrap().count(), 1);
    }
}
