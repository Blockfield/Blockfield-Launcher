//! OS registration for invite links (Tauri deep-link parity).
//!
//! Tauri side is `src-tauri/tauri.conf.json` plus `register_all` on Linux and
//! NSIS `deep_link_protocols` on Windows: the OS hands invite URLs to the
//! launcher, which routes them through the single-instance channel. This
//! module owns the native side: the Linux desktop entry, the Windows class
//! entries, and the runtime `register()`.

/// `blockfield` plus the Discord invite scheme for this build.
pub fn discord_scheme() -> String {
    format!("discord-{}", launcher_app::presence::application_id())
}

/// Schemes the OS must hand to the launcher, in Tauri conf order.
pub fn schemes() -> Vec<String> {
    vec!["blockfield".to_string(), discord_scheme()]
}

#[cfg(any(target_os = "linux", test))]
fn desktop_file_name() -> &'static str {
    if launcher_core::dev::is_dev_build() {
        "blockfield-launcher-dev.desktop"
    } else {
        "blockfield-launcher.desktop"
    }
}

/// Escape string-value control characters (`\\`, `\n`, `\t`, `\r`) per the
/// desktop-entry spec so a value never breaks the `Key=Value` line.
fn escape_desktop_value(raw: &str) -> String {
    let mut value = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => value.push_str("\\\\"),
            '\n' => value.push_str("\\n"),
            '\t' => value.push_str("\\t"),
            '\r' => value.push_str("\\r"),
            _ => value.push(ch),
        }
    }
    value
}

/// Quote one `Exec` argument per the desktop-entry spec, in the order the spec
/// decodes: first the `Exec` parsing layer (enclose in double quotes, escape
/// `"`, '`', `$` and `\` with a backslash, `%` becomes `%%`), then the
/// string-value layer, where every backslash from the first layer is doubled
/// (value escapes are applied first on decode). Field codes (`%U` etc.) are
/// appended by the caller, never quoted here.
fn quote_exec_arg(arg: &str) -> String {
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for ch in arg.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    escape_desktop_value(&quoted)
}

/// Prefer a sibling `icon.png` (user install via `install-linux.sh`),
/// otherwise fall back to the themed `blockfield-launcher` icon installed by
/// the `.deb` package.
fn desktop_icon(exec: &str) -> String {
    if let Some(icon) = std::path::Path::new(exec)
        .parent()
        .map(|dir| dir.join("icon.png"))
        .filter(|path| path.is_file())
    {
        return escape_desktop_value(&icon.to_string_lossy());
    }
    "blockfield-launcher".to_string()
}

/// Linux desktop entry: `Exec` is the current binary, `%U` receives the URL.
pub fn desktop_entry(exec: &str) -> String {
    let quoted = quote_exec_arg(exec);
    let icon = desktop_icon(exec);
    let mime = schemes()
        .iter()
        .map(|scheme| format!("x-scheme-handler/{scheme}"))
        .collect::<Vec<_>>()
        .join(";");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Blockfield Launcher\n\
         Comment=Blockfield game launcher\n\
         Exec={quoted} %U\n\
         Icon={icon}\n\
         Terminal=false\n\
         Categories=Game;\n\
         StartupWMClass=blockfield-launcher\n\
         MimeType={mime};\n"
    )
}

#[cfg(any(target_os = "linux", test))]
fn handler_file_name() -> &'static str {
    if launcher_core::dev::is_dev_build() {
        "blockfield-launcher-dev-handler.desktop"
    } else {
        "blockfield-launcher-handler.desktop"
    }
}

#[cfg(any(target_os = "linux", test))]
fn desktop_entry_lines(contents: &str) -> impl Iterator<Item = &str> {
    let mut in_desktop_entry = false;
    contents.lines().filter(move |line| {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_desktop_entry = trimmed == "[Desktop Entry]";
            return false;
        }
        in_desktop_entry
    })
}

#[cfg(any(target_os = "linux", test))]
fn desktop_kv(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

#[cfg(any(target_os = "linux", test))]
fn packaged_desktop_matches(path: &std::path::Path, exec: &str) -> bool {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return false;
    };
    let quoted_exec = format!("{} %U", quote_exec_arg(exec));
    let plain_exec = format!("{exec} %U");
    let mut has_exec = false;
    let mut mimes = Vec::new();
    for (key, value) in desktop_entry_lines(&contents).filter_map(desktop_kv) {
        if key == "Exec" && (value == quoted_exec || value == plain_exec) {
            has_exec = true;
        } else if key == "MimeType" {
            mimes.extend(value.split(';').map(str::trim));
        }
    }
    has_exec
        && schemes().iter().all(|scheme| {
            let expected = format!("x-scheme-handler/{scheme}");
            mimes.iter().any(|mime| *mime == expected)
        })
}

/// `reg add` argv per scheme (HKCU, no elevation). Kept as data so tests pin
/// the exact keys without touching the registry.
pub fn reg_commands(exe: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    for scheme in schemes() {
        let key = format!(r"HKCU\Software\Classes\{scheme}");
        commands.push(vec![
            "add".into(),
            key.clone(),
            "/ve".into(),
            "/d".into(),
            format!("URL:{scheme} protocol"),
            "/f".into(),
        ]);
        commands.push(vec![
            "add".into(),
            key.clone(),
            "/v".into(),
            "URL Protocol".into(),
            "/d".into(),
            String::new(),
            "/f".into(),
        ]);
        commands.push(vec![
            "add".into(),
            format!(r"{key}\DefaultIcon"),
            "/ve".into(),
            "/d".into(),
            format!("{exe},0"),
            "/f".into(),
        ]);
        commands.push(vec![
            "add".into(),
            format!(r"{key}\shell\open\command"),
            "/ve".into(),
            "/d".into(),
            format!("\"{exe}\" \"%1\""),
            "/f".into(),
        ]);
    }
    commands
}

/// Best-effort registration at startup: never fail the launch, report to
/// stderr. DEV builds skip registration so they never overwrite the
/// production `blockfield://` handler.
pub fn register() -> std::io::Result<()> {
    if launcher_core::dev::is_dev_build() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    return register_linux();
    #[cfg(target_os = "windows")]
    return register_windows();
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn resolve_linux_exec(
    current_exe: &std::path::Path,
    appimage: Option<&std::ffi::OsStr>,
) -> std::path::PathBuf {
    if let Some(path) = appimage
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_file())
    {
        return path;
    }
    current_exe.to_path_buf()
}

#[cfg(any(target_os = "linux", test))]
const APP_ICON_PNG: &[u8] = include_bytes!("../../packaging/assets/256x256.png");

#[cfg(any(target_os = "linux", test))]
fn ensure_user_icon(data_dir: &std::path::Path) -> std::io::Result<()> {
    let icon_path = data_dir.join("icons/hicolor/256x256/apps/blockfield-launcher.png");
    if std::fs::read(&icon_path).ok().as_deref() == Some(APP_ICON_PNG) {
        return Ok(());
    }
    if let Some(parent) = icon_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(icon_path, APP_ICON_PNG)
}

/// A stale visible entry left by 2.0.0/2.0.1 AppImage runs: `Exec` points at
/// an AppImage (or its `/tmp/.mount_*` path, or the current `$APPIMAGE`),
/// never at the user install dir.
#[cfg(any(target_os = "linux", test))]
fn stale_duplicate_points_to_appimage(contents: &str, appimage_path: &str) -> bool {
    if contents.contains(".local/lib/blockfield-launcher/") {
        return false;
    }
    let quoted_appimage = quote_exec_arg(appimage_path);
    desktop_entry_lines(contents)
        .filter_map(desktop_kv)
        .filter(|(key, _)| *key == "Exec")
        .any(|(_, value)| {
            value.to_lowercase().contains("appimage")
                || value.contains("/.mount_")
                || (!appimage_path.is_empty()
                    && (value.contains(appimage_path) || value.contains(&quoted_appimage)))
        })
}

/// Best-effort removal of the stale duplicate. Symlinks are never followed or
/// deleted (`symlink_metadata`); any failure is swallowed by the caller.
#[cfg(any(target_os = "linux", test))]
fn remove_stale_appimage_duplicate(
    user_desktop: &std::path::Path,
    appimage: Option<&std::ffi::OsStr>,
) -> bool {
    let Some(appimage) = appimage.filter(|value| !value.is_empty()) else {
        return false;
    };
    let Ok(meta) = std::fs::symlink_metadata(user_desktop) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(contents) = std::fs::read_to_string(user_desktop) else {
        return false;
    };
    if !stale_duplicate_points_to_appimage(&contents, &appimage.to_string_lossy()) {
        return false;
    }
    std::fs::remove_file(user_desktop).is_ok()
}

#[cfg(any(target_os = "linux", test))]
fn entry_claims_wmclass(contents: &str) -> bool {
    desktop_entry_lines(contents)
        .filter_map(desktop_kv)
        .any(|(key, value)| key == "StartupWMClass" && value == "blockfield-launcher")
}

#[cfg(any(target_os = "linux", test))]
fn entry_is_hidden(contents: &str) -> bool {
    desktop_entry_lines(contents)
        .filter_map(desktop_kv)
        .any(|(key, value)| (key == "NoDisplay" || key == "Hidden") && value == "true")
}

/// Another visible (not hidden, not our handler) `.desktop` claiming our
/// `StartupWMClass`, e.g. a Gear Lever integration entry.
#[cfg(any(target_os = "linux", test))]
fn another_visible_claims_wmclass(
    user_dir: &std::path::Path,
    system_dir: &std::path::Path,
) -> bool {
    for dir in [user_dir, system_dir] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".desktop")
                || name == "blockfield-launcher-handler.desktop"
                || name == "blockfield-launcher-dev-handler.desktop"
            {
                continue;
            }
            let Ok(contents) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            if !entry_is_hidden(&contents) && entry_claims_wmclass(&contents) {
                return true;
            }
        }
    }
    false
}

/// Hidden protocol-handler entry. `Icon`/`StartupWMClass` only when no other
/// visible entry owns the window class (bare AppImage with no integration).
#[cfg(any(target_os = "linux", test))]
fn handler_entry(exec: &str, with_icon_and_wmclass: bool) -> String {
    let quoted = quote_exec_arg(exec);
    let mime = schemes()
        .iter()
        .map(|scheme| format!("x-scheme-handler/{scheme}"))
        .collect::<Vec<_>>()
        .join(";");
    let mut out = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Blockfield Launcher\n\
         Comment=Blockfield game launcher\n\
         Exec={quoted} %U\n"
    );
    if with_icon_and_wmclass {
        out.push_str(&format!("Icon={}\n", desktop_icon(exec)));
    }
    out.push_str("Terminal=false\nCategories=Game;\n");
    if with_icon_and_wmclass {
        out.push_str("StartupWMClass=blockfield-launcher\n");
    }
    out.push_str(&format!("NoDisplay=true\nMimeType={mime};\n"));
    out
}

#[cfg(any(target_os = "linux", test))]
struct LinuxRegistration {
    mime_file: &'static str,
}

#[cfg(any(target_os = "linux", test))]
#[allow(clippy::too_many_arguments)]
fn apply_linux_registration(
    user_dir: &std::path::Path,
    system_dir: &std::path::Path,
    data_dir: &std::path::Path,
    exe: &str,
    appimage: Option<&std::ffi::OsStr>,
    desktop_integration: Option<&std::ffi::OsStr>,
) -> std::io::Result<LinuxRegistration> {
    let name = desktop_file_name();
    let handler = handler_file_name();
    let user_desktop = user_dir.join(name);
    // Cleanup FIRST: a stale duplicate would otherwise match itself below.
    remove_stale_appimage_duplicate(&user_desktop, appimage);
    // `.deb` and `install-linux.sh` entries are reused, never rewritten.
    // XDG gives user entries precedence over system entries, so reuse the
    // system ID only when no user override shadows it.
    let system_desktop = system_dir.join(name);
    let user_exists = std::fs::symlink_metadata(&user_desktop).is_ok();
    if packaged_desktop_matches(&user_desktop, exe)
        || (!user_exists && packaged_desktop_matches(&system_desktop, exe))
    {
        return Ok(LinuxRegistration { mime_file: name });
    }
    // AppImage / other runs fall back to a hidden handler entry.
    let integrated = desktop_integration.is_some_and(|value| !value.is_empty());
    let standalone = !integrated && !another_visible_claims_wmclass(user_dir, system_dir);
    std::fs::create_dir_all(user_dir)?;
    std::fs::write(user_dir.join(handler), handler_entry(exe, standalone))?;
    if standalone
        && desktop_icon(exe) == "blockfield-launcher"
        && let Err(error) = ensure_user_icon(data_dir)
    {
        eprintln!("Cannot install user launcher icon: {error}");
    }
    Ok(LinuxRegistration { mime_file: handler })
}

#[cfg(target_os = "linux")]
fn register_linux() -> std::io::Result<()> {
    let current = std::env::current_exe()?;
    let appimage = std::env::var_os("APPIMAGE");
    let exe = resolve_linux_exec(&current, appimage.as_deref());
    let exe = exe.to_string_lossy().into_owned();
    let desktop_integration = std::env::var_os("DESKTOPINTEGRATION");
    let Some(data_dir) = dirs::data_dir() else {
        return Ok(());
    };
    let registration = apply_linux_registration(
        &data_dir.join("applications"),
        std::path::Path::new("/usr/share/applications"),
        &data_dir,
        &exe,
        appimage.as_deref(),
        desktop_integration.as_deref(),
    )?;
    let name = registration.mime_file;
    for scheme in schemes() {
        let mime = format!("x-scheme-handler/{scheme}");
        if let Err(error) = std::process::Command::new("xdg-mime")
            .arg("default")
            .arg(name)
            .arg(&mime)
            .status()
        {
            eprintln!("Cannot register {mime} handler: {error}");
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn register_windows() -> std::io::Result<()> {
    use std::process::Stdio;
    let exe = std::env::current_exe()?
        .to_string_lossy()
        .replace('/', "\\");
    for args in reg_commands(&exe) {
        if let Err(error) = launcher_core::host_env::command("reg")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            eprintln!("Cannot register deep-link handler ({}): {error}", args[1]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemes_include_blockfield_and_discord_app_id() {
        assert_eq!(
            schemes(),
            vec![
                "blockfield".to_string(),
                format!("discord-{}", launcher_app::presence::APPLICATION_ID),
            ]
        );
    }

    #[test]
    fn linux_exec_prefers_appimage_path_over_ephemeral_mount() {
        let dir = tempfile::tempdir().unwrap();
        let appimage = dir.path().join("blockfield-launcher.AppImage");
        std::fs::write(&appimage, b"appimage").unwrap();
        let mounted = std::path::Path::new("/tmp/.mount_bf/usr/bin/blockfield-launcher");
        assert_eq!(
            resolve_linux_exec(mounted, Some(appimage.as_os_str())),
            appimage
        );
        assert_eq!(resolve_linux_exec(mounted, None), mounted.to_path_buf());
    }

    #[test]
    fn ensure_user_icon_installs_embedded_png_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        ensure_user_icon(dir.path()).unwrap();
        let icon = dir
            .path()
            .join("icons/hicolor/256x256/apps/blockfield-launcher.png");
        assert_eq!(std::fs::read(&icon).unwrap(), APP_ICON_PNG);
        ensure_user_icon(dir.path()).unwrap();
        assert_eq!(std::fs::read(&icon).unwrap(), APP_ICON_PNG);
    }

    #[test]
    fn desktop_entry_advertises_both_handlers() {
        assert_eq!(desktop_file_name(), "blockfield-launcher.desktop");
        let entry = desktop_entry("/opt/blockfield/blockfield-launcher");
        assert!(entry.contains("Exec=\"/opt/blockfield/blockfield-launcher\" %U\n"));
        assert!(entry.contains("Icon=blockfield-launcher\n"));
        assert!(entry.contains("StartupWMClass=blockfield-launcher\n"));
        for scheme in schemes() {
            assert!(entry.contains(&format!("x-scheme-handler/{scheme}")));
        }
        let asset = include_str!("../assets/blockfield-launcher.desktop");
        for scheme in schemes() {
            assert!(
                asset.contains(&format!("x-scheme-handler/{scheme}")),
                "asset desktop file must register {scheme}"
            );
        }
        assert!(asset.contains("%U"));
    }

    #[test]
    fn desktop_entry_uses_sibling_icon_and_matches_packaged_entry() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("blockfield-launcher");
        let icon = dir.path().join("icon.png");
        std::fs::write(&exe, b"elf").unwrap();
        std::fs::write(&icon, b"png").unwrap();

        let entry = desktop_entry(&exe.to_string_lossy());
        assert!(entry.contains(&format!(
            "Icon={}\n",
            escape_desktop_value(&icon.to_string_lossy())
        )));
        assert!(entry.contains("StartupWMClass=blockfield-launcher\n"));

        let packaged = dir.path().join("blockfield-launcher.desktop");
        let mime = schemes()
            .iter()
            .map(|scheme| format!("x-scheme-handler/{scheme}"))
            .collect::<Vec<_>>()
            .join(";");
        std::fs::write(
            &packaged,
            format!(
                "[Desktop Entry]\nExec=/usr/bin/blockfield-launcher %U\nIcon=blockfield-launcher\nMimeType={mime};\n"
            ),
        )
        .unwrap();
        assert!(packaged_desktop_matches(
            &packaged,
            "/usr/bin/blockfield-launcher"
        ));
        assert!(!packaged_desktop_matches(
            &packaged,
            "/opt/other/blockfield-launcher"
        ));
    }

    #[test]
    fn desktop_entry_quotes_exec_per_spec() {
        let line = |exec: &str| {
            desktop_entry(exec)
                .lines()
                .find_map(|line| line.strip_prefix("Exec="))
                .unwrap()
                .to_string()
        };
        // Both escaping layers: the Exec quoting backslash is itself doubled
        // for the string-value layer, so `"` encodes as `\\"` in the file.
        assert_eq!(
            line("/opt/100% ready/la\"uncher"),
            "\"/opt/100%% ready/la\\\\\"uncher\" %U"
        );
        assert_eq!(
            line("/opt/dir with spaces/launcher"),
            "\"/opt/dir with spaces/launcher\" %U"
        );
        assert_eq!(
            line("/opt/a\"b\\c`d$e"),
            "\"/opt/a\\\\\"b\\\\\\\\c\\\\`d\\\\$e\" %U"
        );
        // A plain path is quoted as well, and %U keeps its field-code meaning.
        assert_eq!(
            line("/opt/blockfield/launcher"),
            "\"/opt/blockfield/launcher\" %U"
        );
    }

    /// Tiny spec-following inverse of `quote_exec_arg`, test-only: strips the
    /// caller's ` %U`, undoes the string-value layer (`\\`, `\n`, `\t`, `\r`, `\s`, applied
    /// first on decode), then undoes the Exec layer (quotes, `\`-escapes,
    /// `%%` -> `%`).
    fn unescape_exec_value(exec_value: &str) -> String {
        let quoted = exec_value.strip_suffix(" %U").unwrap_or(exec_value);
        let mut layer1 = String::with_capacity(quoted.len());
        let mut chars = quoted.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => layer1.push('\n'),
                    Some('t') => layer1.push('\t'),
                    Some('r') => layer1.push('\r'),
                    Some('s') => layer1.push(' '),
                    Some(next) => layer1.push(next),
                    None => {}
                }
            } else {
                layer1.push(ch);
            }
        }
        let inner = layer1.strip_prefix('"').unwrap_or(&layer1);
        let inner = inner.strip_suffix('"').unwrap_or(inner);
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if ch == '%' {
                match chars.next() {
                    Some('%') | None => out.push('%'),
                    Some(other) => {
                        out.push('%');
                        out.push(other);
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    #[test]
    fn desktop_entry_exec_round_trips_reserved_chars() {
        for path in [
            "/opt/blockfield/launcher",
            "/opt/dir with spaces/launcher",
            "/opt/100% ready/la\"uncher",
            "/opt/a\"b\\c`d$e",
            "/tmp/`back`-$quote\"-\\-%",
            "/home/u/new\nline/\ttab\r/launcher",
        ] {
            let entry = desktop_entry(path);
            assert!(
                entry.lines().filter(|l| l.starts_with("Exec=")).count() == 1
                    && !entry.contains("\nline"),
                "control chars must not split the entry: {path:?}"
            );
            let exec_value = entry
                .lines()
                .find_map(|line| line.strip_prefix("Exec=").map(str::to_string))
                .unwrap();
            assert_eq!(
                unescape_exec_value(&exec_value),
                path,
                "round-trip {path:?}"
            );
        }
    }

    #[cfg(any(target_os = "linux", test))]
    mod linux_registration {
        use super::*;
        use std::ffi::OsStr;

        fn test_dirs() -> (
            tempfile::TempDir,
            std::path::PathBuf,
            std::path::PathBuf,
            std::path::PathBuf,
        ) {
            let root = tempfile::tempdir().unwrap();
            let user = root.path().join("user");
            let system = root.path().join("system");
            let data = root.path().join("data");
            for dir in [&user, &system, &data] {
                std::fs::create_dir_all(dir).unwrap();
            }
            (root, user, system, data)
        }

        fn mime_value() -> String {
            schemes()
                .iter()
                .map(|scheme| format!("x-scheme-handler/{scheme}"))
                .collect::<Vec<_>>()
                .join(";")
        }

        #[test]
        fn deb_system_match_reuses_packaged_entry_and_writes_nothing() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/usr/bin/blockfield-launcher";
            std::fs::write(
                system.join("blockfield-launcher.desktop"),
                format!(
                    "[Desktop Entry]\nExec={exe} %U\nIcon=blockfield-launcher\nMimeType={};\n",
                    mime_value()
                ),
            )
            .unwrap();
            let registration =
                apply_linux_registration(&user, &system, &data, exe, None, None).unwrap();
            assert_eq!(registration.mime_file, "blockfield-launcher.desktop");
            assert_eq!(
                std::fs::read_dir(&user).unwrap().count(),
                0,
                "matching .deb entry must not be shadowed"
            );
        }

        #[test]
        fn install_sh_user_match_is_reused_and_never_deleted() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/home/u/.local/lib/blockfield-launcher/blockfield-launcher";
            let desktop = user.join("blockfield-launcher.desktop");
            std::fs::write(
                &desktop,
                format!(
                    "[Desktop Entry]\nExec=\"{exe}\" %U\nIcon=/home/u/.local/lib/blockfield-launcher/icon.png\nStartupWMClass=blockfield-launcher\nMimeType={};\n",
                    mime_value()
                ),
            )
            .unwrap();
            // Even with APPIMAGE set, the user install entry is not a duplicate.
            let registration = apply_linux_registration(
                &user,
                &system,
                &data,
                exe,
                Some(OsStr::new("/opt/Blockfield-2.0.1.AppImage")),
                None,
            )
            .unwrap();
            assert_eq!(registration.mime_file, "blockfield-launcher.desktop");
            assert!(desktop.is_file(), "install-linux.sh entry must survive");
            assert!(
                !user.join("blockfield-launcher-handler.desktop").exists(),
                "matching user entry must not gain a handler"
            );
        }

        #[test]
        fn appimage_with_desktopintegration_writes_hidden_handler_without_wmclass() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/opt/Blockfield-2.0.1.AppImage";
            let registration = apply_linux_registration(
                &user,
                &system,
                &data,
                exe,
                Some(OsStr::new(exe)),
                Some(OsStr::new("1")),
            )
            .unwrap();
            assert_eq!(
                registration.mime_file,
                "blockfield-launcher-handler.desktop"
            );
            let handler = std::fs::read_to_string(user.join(registration.mime_file)).unwrap();
            assert!(handler.contains("NoDisplay=true\n"));
            assert!(!handler.contains("StartupWMClass"));
            assert!(!handler.contains("Icon="));
            assert!(handler.contains(&format!("Exec={} %U", quote_exec_arg(exe))));
            for scheme in schemes() {
                assert!(handler.contains(&format!("x-scheme-handler/{scheme}")));
            }
            assert!(
                !data
                    .join("icons/hicolor/256x256/apps/blockfield-launcher.png")
                    .exists(),
                "integrated run must not install a competing icon"
            );
        }

        #[test]
        fn appimage_with_visible_gear_lever_entry_omits_wmclass() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/opt/Blockfield-2.0.1.AppImage";
            std::fs::write(
                user.join("blockfieldlauncher.desktop"),
                "[Desktop Entry]\nType=Application\nName=Blockfield Launcher\nExec=/home/u/.local/bin/gearlever --launch foo %U\nStartupWMClass=blockfield-launcher\n",
            )
            .unwrap();
            let registration =
                apply_linux_registration(&user, &system, &data, exe, Some(OsStr::new(exe)), None)
                    .unwrap();
            let handler = std::fs::read_to_string(user.join(registration.mime_file)).unwrap();
            assert!(handler.contains("NoDisplay=true\n"));
            assert!(!handler.contains("StartupWMClass"));
            assert!(!handler.contains("Icon="));
        }

        #[test]
        fn bare_appimage_writes_handler_with_icon_wmclass_and_installs_icon() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/opt/Blockfield-2.0.1.AppImage";
            // Hidden entries do not own the window class.
            std::fs::write(
                user.join("old-hidden.desktop"),
                "[Desktop Entry]\nNoDisplay=true\nStartupWMClass=blockfield-launcher\n",
            )
            .unwrap();
            let registration =
                apply_linux_registration(&user, &system, &data, exe, Some(OsStr::new(exe)), None)
                    .unwrap();
            let handler = std::fs::read_to_string(user.join(registration.mime_file)).unwrap();
            assert!(handler.contains("NoDisplay=true\n"));
            assert!(handler.contains("Icon=blockfield-launcher\n"));
            assert!(handler.contains("StartupWMClass=blockfield-launcher\n"));
            assert_eq!(
                std::fs::read(data.join("icons/hicolor/256x256/apps/blockfield-launcher.png"))
                    .unwrap(),
                APP_ICON_PNG
            );
        }

        #[test]
        fn stale_appimage_duplicate_is_deleted_before_packaged_check() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/opt/Blockfield-2.0.1.AppImage";
            // Stale 2.0.x entry: visible, claims the WM class, Exec is AppImage.
            std::fs::write(
                user.join("blockfield-launcher.desktop"),
                format!(
                    "[Desktop Entry]\nExec={} %U\nIcon=blockfield-launcher\nStartupWMClass=blockfield-launcher\nMimeType={};\n",
                    quote_exec_arg(exe),
                    mime_value()
                ),
            )
            .unwrap();
            let registration =
                apply_linux_registration(&user, &system, &data, exe, Some(OsStr::new(exe)), None)
                    .unwrap();
            // Without cleanup-first ordering the stale file would match itself
            // and be reused; instead it is gone and the handler takes over.
            assert!(!user.join("blockfield-launcher.desktop").exists());
            assert_eq!(
                registration.mime_file,
                "blockfield-launcher-handler.desktop"
            );
        }

        #[test]
        fn stale_cleanup_ignores_empty_appimage_and_symlinks() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/opt/Blockfield-2.0.1.AppImage";
            let stale = format!(
                "[Desktop Entry]\nExec={} %U\nStartupWMClass=blockfield-launcher\nMimeType={};\n",
                quote_exec_arg(exe),
                mime_value()
            );
            let desktop = user.join("blockfield-launcher.desktop");
            std::fs::write(&desktop, &stale).unwrap();
            // Empty APPIMAGE: no cleanup (and the stale file then matches, so
            // it is reused as-is rather than replaced by a handler).
            let registration =
                apply_linux_registration(&user, &system, &data, exe, Some(OsStr::new("")), None)
                    .unwrap();
            assert!(desktop.is_file());
            assert_eq!(registration.mime_file, "blockfield-launcher.desktop");
        }

        #[cfg(unix)]
        #[test]
        fn stale_cleanup_never_deletes_symlinks() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/opt/Blockfield-2.0.1.AppImage";
            let target = user.join("real-target.desktop");
            std::fs::write(
                &target,
                format!(
                    "[Desktop Entry]\nExec={} %U\nStartupWMClass=blockfield-launcher\nMimeType={};\n",
                    quote_exec_arg(exe),
                    mime_value()
                ),
            )
            .unwrap();
            let desktop = user.join("blockfield-launcher.desktop");
            std::os::unix::fs::symlink(&target, &desktop).unwrap();
            let registration =
                apply_linux_registration(&user, &system, &data, exe, Some(OsStr::new(exe)), None)
                    .unwrap();
            assert!(
                std::fs::symlink_metadata(&desktop)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlinked desktop entry must survive cleanup"
            );
            // Because the symlink was preserved and matches `exe` + schemes(),
            // registration reuses it without rewriting or adding a handler.
            assert_eq!(registration.mime_file, "blockfield-launcher.desktop");
        }

        #[test]
        fn shadowing_user_entry_prevents_reusing_system_desktop_id() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/usr/bin/blockfield-launcher";
            std::fs::write(
                system.join("blockfield-launcher.desktop"),
                format!(
                    "[Desktop Entry]\nExec={exe} %U\nIcon=blockfield-launcher\nMimeType={};\n",
                    mime_value()
                ),
            )
            .unwrap();
            let stale_user = user.join("blockfield-launcher.desktop");
            let stale_contents = "[Desktop Entry]\nType=Application\nExec=/removed/old.AppImage %U\nStartupWMClass=blockfield-launcher\n";
            std::fs::write(&stale_user, stale_contents).unwrap();

            let registration =
                apply_linux_registration(&user, &system, &data, exe, None, None).unwrap();
            assert_eq!(
                registration.mime_file,
                "blockfield-launcher-handler.desktop"
            );
            assert_eq!(
                std::fs::read_to_string(&stale_user).unwrap(),
                stale_contents,
                "shadowing user entry must not be rewritten"
            );
        }

        #[test]
        fn spaced_wmclass_entry_suppresses_handler_wmclass() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/opt/Blockfield-2.0.1.AppImage";
            std::fs::write(
                user.join("blockfieldlauncher.desktop"),
                "[Desktop Entry]\nType = Application\nStartupWMClass = blockfield-launcher\n",
            )
            .unwrap();
            let registration =
                apply_linux_registration(&user, &system, &data, exe, Some(OsStr::new(exe)), None)
                    .unwrap();
            let handler = std::fs::read_to_string(user.join(registration.mime_file)).unwrap();
            assert!(!handler.contains("StartupWMClass"));
            assert!(!handler.contains("Icon="));
        }

        #[test]
        fn desktop_action_exec_does_not_satisfy_packaged_match() {
            let (_root, user, system, data) = test_dirs();
            let exe = "/usr/bin/blockfield-launcher";
            let user_desktop = user.join("blockfield-launcher.desktop");
            let user_contents = format!(
                "[Desktop Entry]\nType=Application\nExec=/removed/old.AppImage %U\nMimeType={};\n\n[Desktop Action open]\nName=Open\nExec={exe} %U\n",
                mime_value()
            );
            std::fs::write(&user_desktop, &user_contents).unwrap();

            let registration =
                apply_linux_registration(&user, &system, &data, exe, None, None).unwrap();
            assert_eq!(
                registration.mime_file,
                "blockfield-launcher-handler.desktop"
            );
            assert_eq!(
                std::fs::read_to_string(&user_desktop).unwrap(),
                user_contents,
                "user file with mismatched primary Exec must be preserved"
            );
        }
    }

    #[test]
    fn windows_commands_register_both_schemes() {
        let commands = reg_commands(r"C:\Blockfield\blockfield-launcher.exe");
        // Four `reg add` calls per scheme (protocol, flag, icon, command).
        assert_eq!(commands.len(), 4 * schemes().len());
        let flat = commands
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        for scheme in schemes() {
            assert!(flat.contains(&format!(r"Software\Classes\{scheme}")));
            assert!(flat.contains("URL Protocol"));
        }
        assert!(flat.contains(r#""C:\Blockfield\blockfield-launcher.exe" "%1""#));
    }
}
