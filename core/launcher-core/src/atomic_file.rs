//! Crash-safe replacement of small state files.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static WRITES: Mutex<()> = Mutex::new(());

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

/// Where [`quarantine`] keeps an unreadable `path`.
pub fn corrupt_path(path: &Path) -> PathBuf {
    sibling(path, ".corrupt")
}

/// Replaces `path` in one step: a crash or a full disk leaves either the old
/// contents or the new ones. The file is readable by its owner only.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let _write = WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let temporary = sibling(path, ".tmp");
    let result =
        write_synced(&temporary, contents).and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn write_synced(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Moves an unreadable file aside, so the next save does not destroy it.
pub fn quarantine(path: &Path) -> std::io::Result<PathBuf> {
    let target = corrupt_path(path);
    std::fs::rename(path, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_contents_and_leaves_no_temporary_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.json");
        std::fs::write(sibling(&path, ".tmp"), b"left by a crash").unwrap();
        write_private(&path, b"first").unwrap();
        write_private(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_write_keeps_the_previous_contents() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.json");
        write_private(&path, b"saved").unwrap();
        std::fs::create_dir(sibling(&path, ".tmp")).unwrap();
        assert!(write_private(&path, b"lost").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"saved");
    }

    #[cfg(unix)]
    #[test]
    fn replaced_file_is_private_even_if_it_was_readable() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.json");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
