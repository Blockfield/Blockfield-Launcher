//! Workshop role gating, ported from `src/lib/workshop.ts:1-7`
//! (used by `src/app/App.tsx:103` to gate the Workshop profile tab).

/// Authoritative map-edit site roles permitted to access the Workshop profile.
pub const WORKSHOP_ROLES: [&str; 4] = ["builder", "moderator", "admin", "owner"];

/// `hasWorkshopAccess`: only a loaded canonical role passes; `None` covers
/// TS `null`/`undefined`, and `Some("")` is falsy there too.
pub fn has_workshop_access(role: Option<&str>) -> bool {
    role.is_some_and(|role| WORKSHOP_ROLES.contains(&role))
}

/// Staff enter the test server by role, everyone else (builders too) by the
/// separate tester mark of the public profile.
pub fn has_test_access(role: Option<&str>, tester: bool) -> bool {
    tester || matches!(role, Some("moderator" | "admin" | "owner"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workshop_access_requires_exact_canonical_role() {
        for role in ["builder", "moderator", "admin", "owner"] {
            assert!(has_workshop_access(Some(role)));
        }
        for denied in [
            None,
            Some(""),
            Some("player"),
            Some("Admin"),
            Some(" builder"),
        ] {
            assert!(!has_workshop_access(denied));
        }
    }

    #[test]
    fn builders_need_the_tester_mark_for_the_test_server() {
        for role in ["moderator", "admin", "owner"] {
            assert!(has_test_access(Some(role), false));
        }
        for role in [None, Some(""), Some("builder")] {
            assert!(!has_test_access(role, false));
            assert!(has_test_access(role, true));
        }
    }
}
