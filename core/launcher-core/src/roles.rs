//! What the public profile's `roles` open in the launcher.
//!
//! Admins and owners hold every right. Moderator, builder and tester are
//! independent privileges: a player has any mix of them.

fn holds(roles: &[String], privilege: &str) -> bool {
    roles
        .iter()
        .any(|role| role == privilege || role == "admin" || role == "owner")
}

pub fn has_workshop_access(roles: &[String]) -> bool {
    holds(roles, "builder")
}

pub fn has_test_access(roles: &[String]) -> bool {
    holds(roles, "tester")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privileges_are_independent_and_staff_hold_them_all() {
        for (roles, workshop, test) in [
            (vec![], false, false),
            (vec!["moderator"], false, false),
            (vec!["builder"], true, false),
            (vec!["tester"], false, true),
            (vec!["moderator", "builder", "tester"], true, true),
            (vec!["admin"], true, true),
            (vec!["owner"], true, true),
            (vec!["Admin", " builder", ""], false, false),
        ] {
            let roles: Vec<String> = roles.into_iter().map(str::to_string).collect();
            assert_eq!(has_workshop_access(&roles), workshop, "{roles:?}");
            assert_eq!(has_test_access(&roles), test, "{roles:?}");
        }
    }
}
