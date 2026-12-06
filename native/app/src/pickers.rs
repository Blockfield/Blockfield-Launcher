//! Native file pickers (G1). Ports the Tauri `@tauri-apps/plugin-dialog`
//! behaviour from `FirstRunScreen.tsx` (`handleBrowse`) and
//! `SettingsScreen.tsx` (`handleBrowse`, `handleBrowsePng`):
//! game-dir is a folder picker whose result gains a `Blockfield` suffix,
//! java is a file picker, skin/cape are PNG-only file pickers.
//!
//! The `pick_*` wrappers own the modal `rfd` dialog (Windows+Linux only,
//! like the rest of the native shell); the `apply_*` helpers own the UI
//! update so tests drive them without opening a dialog. A cancelled dialog
//! is a silent no-op on both screens, exactly like Tauri's `if (selected)`
//! guard; only FirstRun dialog *errors* surface in the UI, and `rfd` folds
//! failures into `None`, so there is no error path to mirror here.
use launcher_core::tr;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{AppWindow, SettingsForm};
use slint::ComponentHandle;

static PICKER_OPEN: AtomicBool = AtomicBool::new(false);

/// Run a native file/folder picker off the Slint/winit UI thread so the OS
/// event loop stays responsive while the dialog is open (blocking the UI thread
/// triggers Wayland `Broken pipe` disconnects on COSMIC and stalls the Win32
/// message pump on Windows). Overlapping clicks while a dialog is open are
/// ignored, and panics inside the picker still release the guard.
pub fn spawn_picker<F, A>(weak: slint::Weak<AppWindow>, pick: F, apply: A)
where
    F: FnOnce() -> Option<String> + Send + 'static,
    A: FnOnce(&AppWindow, Option<String>) + Send + 'static,
{
    if PICKER_OPEN
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    std::thread::spawn(move || {
        let picked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(pick))
            .ok()
            .flatten();
        PICKER_OPEN.store(false, Ordering::SeqCst);
        let _ = weak.upgrade_in_event_loop(move |app| {
            apply(&app, picked);
        });
    });
}

/// Tauri FirstRun/Settings error text for a failed browse.
pub fn browse_error() -> &'static str {
    tr!(
        "Не удалось открыть выбор файла. Укажи путь вручную или повтори.",
        "Не вдалося відкрити вибір файлу. Вкажи шлях вручну або повтори.",
        "Couldn't open the file picker. Enter the path manually or try again."
    )
}

const PACK_VERSION_MARKER: &str = ".blockfield-pack-version";
const GAME_DIR_MARKERS: &[&str] = &[
    PACK_VERSION_MARKER,
    "mods",
    "versions",
    "options.txt",
    "saves",
    "java",
];

fn has_pack_marker(dir: &std::path::Path) -> bool {
    dir.join(PACK_VERSION_MARKER).is_file()
}

fn looks_like_game_dir(dir: &std::path::Path) -> bool {
    GAME_DIR_MARKERS.iter().any(|name| dir.join(name).exists())
}

/// Find an immediate child directory named `Blockfield` (case-insensitive),
/// preferring one with a `.blockfield-pack-version` marker and otherwise
/// choosing deterministically by entry name to preserve actual on-disk casing.
fn nested_blockfield_child(dir: &std::path::Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut matches: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            if !name.eq_ignore_ascii_case("blockfield") {
                return None;
            }
            entry.file_type().ok()?.is_dir().then_some(name)
        })
        .collect();
    matches.sort();
    matches
        .iter()
        .find(|name| has_pack_marker(&dir.join(name)))
        .cloned()
        .or_else(|| matches.into_iter().next())
}

/// Port of `selectedGameDirectory` (`src/lib/game-directory.ts`): a parent
/// already named `Blockfield` (any case, trailing separators ignored) is
/// kept as-is, otherwise `Blockfield` is appended with the parent's own
/// separator mix (backslash wins, so Windows/UNC parents stay native).
pub fn selected_game_directory(parent: &str) -> String {
    let trimmed = parent.trim_end_matches(['/', '\\']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or("");
    if base.eq_ignore_ascii_case("blockfield") {
        return parent.to_string();
    }
    let sep = if parent.contains('\\') { '\\' } else { '/' };
    format!("{trimmed}{sep}Blockfield")
}

/// Resolve a folder returned by the OS folder picker.
///
/// Extends [`selected_game_directory`] to handle Windows' `IFileOpenDialog`
/// (`FOS_PICKFOLDERS`) quirk where single-clicking a child folder with the
/// same name as its parent (`...\Blockfield\Blockfield`) returns the parent
/// (`...\Blockfield`). When the picked folder is already named `Blockfield`
/// and contains a direct child directory also named `Blockfield`, descend
/// into that child if the parent has no `.blockfield-pack-version` while the
/// child does, or if the parent has no game-directory markers at all.
pub fn resolve_picked_game_directory(parent: &str) -> String {
    let trimmed = parent.trim_end_matches(['/', '\\']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or("");
    if !base.eq_ignore_ascii_case("blockfield") {
        return selected_game_directory(parent);
    }
    let dir = std::path::Path::new(parent);
    let Some(child_name) = nested_blockfield_child(dir) else {
        return parent.to_string();
    };
    let child_path = dir.join(&child_name);
    let should_descend =
        (!has_pack_marker(dir) && has_pack_marker(&child_path)) || !looks_like_game_dir(dir);
    if !should_descend {
        return parent.to_string();
    }
    child_path.to_string_lossy().into_owned()
}

/// Folder picker for the game directory (`Select Game Directory`).
pub fn pick_game_dir() -> Option<String> {
    rfd::FileDialog::new()
        .set_title("Select Game Directory")
        .pick_folder()
        .map(|path| path.to_string_lossy().into_owned())
}

/// File picker for the Java executable (`Select Java Executable`).
pub fn pick_java() -> Option<String> {
    rfd::FileDialog::new()
        .set_title("Select Java Executable")
        .pick_file()
        .map(|path| path.to_string_lossy().into_owned())
}

/// PNG-only file picker for skin/cape textures (Tauri passes only a filter).
pub fn pick_png() -> Option<String> {
    rfd::FileDialog::new()
        .add_filter("PNG", &["png"])
        .pick_file()
        .map(|path| path.to_string_lossy().into_owned())
}

/// Settings dir/java browse: folder gains the `Blockfield` suffix, java is
/// stored verbatim; either marks the form edited like a manual edit.
pub fn apply_settings_browse(app: &AppWindow, field: &str, picked: Option<String>) {
    let expected_workshop = app.global::<SettingsForm>().get_data().workshop;
    apply_settings_browse_for_profile(app, expected_workshop, field, picked);
}

/// Apply a settings browse result only when the profile active at dialog open
/// is still selected when the picker returns (guards against background profile
/// switches while the async dialog is open).
pub fn apply_settings_browse_for_profile(
    app: &AppWindow,
    expected_workshop: bool,
    field: &str,
    picked: Option<String>,
) {
    let Some(path) = picked else { return };
    let form = app.global::<SettingsForm>();
    let mut data = form.get_data();
    if data.workshop != expected_workshop {
        return;
    }
    if field == "dir" {
        data.game_dir = resolve_picked_game_directory(&path).into();
    } else if field == "java" {
        data.java_path = path.into();
    } else {
        return;
    }
    form.set_data(data);
    form.invoke_edited();
}

/// FirstRun game-dir browse: folder gains the `Blockfield` suffix (or descends
/// into a nested `Blockfield/Blockfield` child when the OS picker returns the
/// outer wrapper directory).
pub fn apply_firstrun_browse_dir(app: &AppWindow, picked: Option<String>) {
    if let Some(path) = picked {
        app.set_firstrun_game_dir(resolve_picked_game_directory(&path).into());
    }
}

/// FirstRun java browse: path stored verbatim.
pub fn apply_firstrun_browse_java(app: &AppWindow, picked: Option<String>) {
    if let Some(path) = picked {
        app.set_firstrun_java_path(path.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init() {
        // Testing backend is thread-local; call per test thread instead of Once.
        i_slint_backend_testing::init_no_event_loop();
    }

    #[test]
    fn game_directory_gains_blockfield_suffix() {
        assert_eq!(
            selected_game_directory("/home/player/Games"),
            "/home/player/Games/Blockfield"
        );
        assert_eq!(selected_game_directory("/"), "/Blockfield");
        assert_eq!(
            selected_game_directory("D:\\Games"),
            "D:\\Games\\Blockfield"
        );
        assert_eq!(selected_game_directory("D:\\"), "D:\\Blockfield");
        assert_eq!(
            selected_game_directory("\\\\server\\share\\Games"),
            "\\\\server\\share\\Games\\Blockfield"
        );
    }

    #[test]
    fn game_directory_keeps_existing_blockfield() {
        for parent in [
            "/games/Blockfield",
            "/games/BlockField/",
            "D:\\Games\\BLOCKFIELD",
            "D:\\Games\\Blockfield\\",
        ] {
            assert_eq!(selected_game_directory(parent), parent);
        }
    }

    #[test]
    fn picked_game_directory_descends_into_nested_blockfield_child() {
        let tmp = std::env::temp_dir().join(format!(
            "blockfield-nested-picker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let outer = tmp.join("Blockfield");
        let inner = outer.join("BlockField");
        std::fs::create_dir_all(&inner).unwrap();

        let outer_str = outer.to_string_lossy().to_string();
        let inner_str = inner.to_string_lossy().to_string();

        // 1. Empty wrapper `Blockfield/` containing `BlockField/` descends to child.
        assert_eq!(resolve_picked_game_directory(&outer_str), inner_str);

        // 2. Directly picking `Blockfield/BlockField` stays on the child.
        assert_eq!(resolve_picked_game_directory(&inner_str), inner_str);

        // 3. Partially polluted wrapper (no pack marker) + installed child descends to child.
        std::fs::create_dir_all(outer.join("java")).unwrap();
        std::fs::write(inner.join(PACK_VERSION_MARKER), "hash\n2.84.0\n").unwrap();
        assert_eq!(resolve_picked_game_directory(&outer_str), inner_str);

        // 4. Complete install in outer `Blockfield/` (has pack marker) stays on outer.
        std::fs::write(outer.join(PACK_VERSION_MARKER), "hash\n2.84.0\n").unwrap();
        assert_eq!(resolve_picked_game_directory(&outer_str), outer_str);

        // 5. Non-nested `Blockfield/` (no child dir) stays as-is.
        std::fs::remove_dir_all(&inner).unwrap();
        std::fs::remove_file(outer.join(PACK_VERSION_MARKER)).unwrap();
        std::fs::remove_dir_all(outer.join("java")).unwrap();
        assert_eq!(resolve_picked_game_directory(&outer_str), outer_str);

        // 6. Regular non-Blockfield parent still appends `Blockfield` once.
        let regular = tmp.join("Games");
        std::fs::create_dir_all(regular.join("Blockfield").join("Blockfield")).unwrap();
        assert_eq!(
            resolve_picked_game_directory(&regular.to_string_lossy()),
            regular.join("Blockfield").to_string_lossy()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn browse_apply_updates_form_and_firstrun() {
        init();
        let app = AppWindow::new().expect("test window");
        crate::settings_tabs::wire(&app, None);
        apply_settings_browse(&app, "dir", Some("/home/player/Games".into()));
        assert_eq!(
            app.global::<SettingsForm>().get_data().game_dir,
            "/home/player/Games/Blockfield"
        );
        assert!(app.global::<SettingsForm>().get_dirty());
        apply_settings_browse(&app, "java", Some("/usr/bin/java".into()));
        assert_eq!(
            app.global::<SettingsForm>().get_data().java_path,
            "/usr/bin/java"
        );
        // Cancel and unknown fields leave the form untouched.
        let before = app.global::<SettingsForm>().get_data();
        apply_settings_browse(&app, "dir", None);
        apply_settings_browse(&app, "other", Some("x".into()));
        // A stale result from a different profile is dropped without dirtying.
        let mut switched = app.global::<SettingsForm>().get_data();
        switched.workshop = !switched.workshop;
        app.global::<SettingsForm>().set_data(switched.clone());
        app.global::<SettingsForm>().set_dirty(false);
        apply_settings_browse_for_profile(
            &app,
            !switched.workshop,
            "dir",
            Some("/stale/other".into()),
        );
        assert_eq!(
            app.global::<SettingsForm>().get_data().game_dir,
            before.game_dir
        );
        assert!(!app.global::<SettingsForm>().get_dirty());
        apply_firstrun_browse_dir(&app, Some("D:\\Games".into()));
        assert_eq!(app.get_firstrun_game_dir(), "D:\\Games\\Blockfield");
        apply_firstrun_browse_java(&app, Some("C:\\java.exe".into()));
        assert_eq!(app.get_firstrun_java_path(), "C:\\java.exe");
        apply_firstrun_browse_dir(&app, None);
        assert_eq!(app.get_firstrun_game_dir(), "D:\\Games\\Blockfield");
    }

    #[test]
    fn spawn_picker_runs_off_ui_thread_guards_overlap_and_recovers_from_panic() {
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};

        init();
        let app = AppWindow::new().expect("test window");
        let ui_thread = std::thread::current().id();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker_off_ui = Arc::new(AtomicBool::new(false));
        let overlap_ran = Arc::new(AtomicBool::new(false));

        let e = entered.clone();
        let r = release.clone();
        let off = worker_off_ui.clone();
        spawn_picker(
            app.as_weak(),
            move || {
                off.store(std::thread::current().id() != ui_thread, Ordering::SeqCst);
                e.wait();
                r.wait();
                Some("/tmp/picked".into())
            },
            |_app, _picked| {},
        );
        // Caller returned immediately without blocking; worker is now inside pick().
        entered.wait();
        let ov = overlap_ran.clone();
        spawn_picker(
            app.as_weak(),
            move || {
                ov.store(true, Ordering::SeqCst);
                None
            },
            |_app, _picked| {},
        );
        release.wait();

        let deadline = Instant::now() + Duration::from_secs(2);
        while PICKER_OPEN.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!PICKER_OPEN.load(Ordering::SeqCst));
        assert!(worker_off_ui.load(Ordering::SeqCst));
        assert!(!overlap_ran.load(Ordering::SeqCst));

        // A panicking picker must release the guard so later clicks still work.
        let done = Arc::new(AtomicBool::new(false));
        let done_flag = done.clone();
        spawn_picker(
            app.as_weak(),
            move || -> Option<String> {
                done_flag.store(true, Ordering::SeqCst);
                panic!("simulated dialog backend failure");
            },
            |_app, _picked| {},
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while (!done.load(Ordering::SeqCst) || PICKER_OPEN.load(Ordering::SeqCst))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done.load(Ordering::SeqCst));
        assert!(!PICKER_OPEN.load(Ordering::SeqCst));
    }
}
