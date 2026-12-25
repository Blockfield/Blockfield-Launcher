//! Consolidated Layer-1/unit integration suite: one test binary instead of
//! twelve, so the huge Slint link happens once per OS (was ~15 links).
//!
//! Everything here shares the `init_no_event_loop` testing backend (the
//! platform is thread-local, so every thread installs its own backend once)
//! or uses no Slint backend at all. Kept as separate binaries: the `HOME`-mutating
//! tests (process-global env races) and the `init_integration_test_with_system_time`
//! event-loop tests (one event-loop proxy per process).

pub(crate) fn init_slint() {
    thread_local! { static INIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
    INIT.with(|init| {
        if !init.get() {
            i_slint_backend_testing::init_no_event_loop();
            init.set(true);
        }
    });
}

mod auth_firstrun_parity;
mod d6_parity;
mod init_failure;
mod self_update_e2e;
mod settings_backend;
mod test_switch;
mod uninstall_cleanup;
mod unsaved_settings;
