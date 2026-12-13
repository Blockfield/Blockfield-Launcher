//! Small validators, ported from `src/lib/ram.ts`, `src/lib/username.ts` and
//! `src/lib/game-directory.ts`. Proven equal by `tests/parity.rs`.

/// `ram.ts:1` — whole GiB steps the UI may offer, capped at 32.
pub fn ram_limit_gb(max_ram_mb: f64) -> f64 {
    // JS Math.min/Math.max propagate NaN; Rust f64::min/max do not, so keep it.
    if max_ram_mb.is_nan() {
        return f64::NAN;
    }
    0f64.max(32f64.min((max_ram_mb / 1024.0).floor()))
}

/// `ram.ts:5` — clamp to `[2, max]`, non-finite input falls back to 2.
/// Nesting matches the TS (`Math.min(max, Math.max(2, …))`).
pub fn clamp_ram_gb(value: f64, max: f64) -> f64 {
    // `Number.isFinite(value) ? Math.round(value) : 2`: ±Infinity falls back to 2.
    let rounded = if value.is_finite() {
        crate::fmt::js_round(value)
    } else {
        2.0
    };
    rounded.max(2.0).min(max)
}

/// `username.ts:5` — same rule as the backend; reuses `config::valid_username`
/// instead of duplicating the regex (brief: do not duplicate).
pub fn is_valid_username(name: &str) -> bool {
    crate::config::valid_username(name.trim())
}

/// `username.ts:9` hint shown under the nickname field.
pub fn username_hint() -> &'static str {
    crate::tr!(
        "Ник в Minecraft (3–16 букв, цифр или _).",
        "Нік у Minecraft (3–16 літер, цифр або _).",
        "Minecraft nickname (3–16 letters, digits or _)."
    )
}

/// `game-directory.ts:4` — keep a `Blockfield` folder, else append one.
/// Join mirrors the Tauri reference (`@tauri-apps/api/path` goes through the
/// backend `plugin:path|join`, tauri 2.12.1 `src/path/plugin.rs`): append the
/// platform separator unless empty/trailing-sep, then normalize separators
/// (`PathBuf::push` alone keeps `/` on Windows, which Tauri never emits).
pub fn selected_game_directory(parent: &str) -> String {
    let name = parent
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    if name.to_lowercase() == "blockfield" {
        return parent.to_owned();
    }
    let mut out = parent.to_owned();
    if !parent.is_empty() && !parent.ends_with('/') && !parent.ends_with('\\') {
        out.push(std::path::MAIN_SEPARATOR);
    }
    out.push_str("Blockfield");
    if std::path::MAIN_SEPARATOR == '\\' {
        out.replace('/', "\\")
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_limits_and_clamping_handle_bounds_and_non_finite() {
        assert_eq!(ram_limit_gb(65536.0), 32.0);
        assert_eq!(ram_limit_gb(-100.0), 0.0);
        assert!(ram_limit_gb(f64::NAN).is_nan());
        assert_eq!(clamp_ram_gb(f64::NAN, 16.0), 2.0);
        assert_eq!(clamp_ram_gb(f64::INFINITY, 8.0), 2.0);
        assert_eq!(clamp_ram_gb(20.0, 16.0), 16.0);
        assert_eq!(clamp_ram_gb(1.0, 16.0), 2.0);
    }

    #[test]
    fn selected_game_directory_appends_blockfield_once() {
        assert_eq!(selected_game_directory("/x/BLOCKFIELD"), "/x/BLOCKFIELD");
        assert_eq!(
            selected_game_directory("/home/u/.games/"),
            if std::path::MAIN_SEPARATOR == '\\' {
                "\\home\\u\\.games\\Blockfield"
            } else {
                "/home/u/.games/Blockfield"
            }
        );
    }

    use crate::i18n::{set_current, test_serial, Lang};

    #[test]
    fn username_hint_follows_language() {
        let _guard = test_serial();
        set_current(Lang::Ru);
        assert_eq!(username_hint(), "Ник в Minecraft (3–16 букв, цифр или _).");
        set_current(Lang::Uk);
        assert_eq!(username_hint(), "Нік у Minecraft (3–16 літер, цифр або _).");
        set_current(Lang::En);
        assert_eq!(
            username_hint(),
            "Minecraft nickname (3–16 letters, digits or _)."
        );
        set_current(Lang::Ru);
    }
}
