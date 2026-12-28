//! Command line of the test build: fixture states, captures, the e2e walk and
//! self-checks. Only the `harness` feature compiles it; players never get it.

use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Model, Timer};

use crate::{
    AppWindow, MainMotion, PreviewHost, capture, e2e, fixtures, idle_self_check, settings_fixtures,
    skin, window_activity::Activity,
};

const STATE_VAR: &str = "BLOCKFIELD_CAPTURE_STATE";

#[derive(Default)]
pub struct Options {
    fixtures: bool,
    state: Option<String>,
    scenario: Option<String>,
    capture_dir: Option<String>,
    e2e_dir: Option<String>,
    e2e_golden: Option<String>,
    e2e_update: bool,
    idle_seconds: Option<u64>,
    smoke_text: Option<String>,
    freeze_motion: bool,
    self_check: bool,
    idle_self_check: bool,
}

/// Timers that must live as long as the event loop.
pub type Timers = [Option<Timer>; 2];

impl Options {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = Self {
            state: std::env::var(STATE_VAR).ok(),
            fixtures: std::env::var_os(STATE_VAR).is_some(),
            ..Self::default()
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--capture-dir" => options.capture_dir = Some(value()?),
                "--e2e" => options.e2e_dir = Some(value()?),
                "--e2e-golden" => options.e2e_golden = Some(value()?),
                "--e2e-update-goldens" => options.e2e_update = true,
                "--state" => options.state = Some(value()?),
                "--scenario" => options.scenario = Some(value()?),
                "--smoke-text" => options.smoke_text = Some(value()?),
                "--idle-seconds" => {
                    let seconds = value()?.parse().map_err(|e| format!("{arg}: {e}"))?;
                    options.idle_seconds = Some(seconds);
                }
                "--freeze-motion" => options.freeze_motion = true,
                "--self-check" => options.self_check = true,
                "--idle-self-check" => options.idle_self_check = true,
                _ => return Err(format!("Unknown argument: {arg}")),
            }
            options.fixtures |= matches!(
                arg.as_str(),
                "--state"
                    | "--scenario"
                    | "--e2e"
                    | "--capture-dir"
                    | "--e2e-golden"
                    | "--e2e-update-goldens"
            );
        }
        if options.e2e_dir.is_some() && options.e2e_golden.is_none() {
            return Err("--e2e needs --e2e-golden <dir>".into());
        }
        Ok(options)
    }

    pub fn uses_fixtures(&self) -> bool {
        self.fixtures
    }

    pub fn start(
        self,
        app: &AppWindow,
        skin_host: &Rc<PreviewHost>,
        activity: &Rc<Activity>,
        dev: bool,
    ) -> Result<Timers, Box<dyn std::error::Error>> {
        if self.freeze_motion {
            app.global::<MainMotion>().set_enabled(false);
        }
        if self.fixtures {
            let scenario = self.scenario.as_deref().unwrap_or("default");
            apply_state(app, self.state.as_deref().unwrap_or("main"), scenario)?;
            app.set_dev_build(dev);
        }
        if self.self_check {
            skin::arm_self_check(app, skin_host);
        }
        if self.idle_self_check {
            idle_self_check::arm(app, activity);
        }
        let capture = self
            .capture_dir
            .map(|path| capture::start(app, skin_host, path.into()))
            .transpose()?;
        let walk = self
            .e2e_dir
            .zip(self.e2e_golden)
            .map(|(out, golden)| {
                e2e::start(app, skin_host, out.into(), golden.into(), self.e2e_update)
            })
            .transpose()?;
        if let Some(seconds) = self.idle_seconds {
            quit_after(app, seconds, self.smoke_text);
        }
        Ok([capture, walk])
    }
}

fn apply_state(
    app: &AppWindow,
    state: &str,
    scenario: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    match state {
        "settings-general" | "settings-runtime" | "settings-commands" => {
            settings_fixtures::apply(app, state, scenario)?;
        }
        "settings-skin" => fixtures::apply_settings(app)?,
        "stats" => fixtures::apply_stats(app, scenario)?,
        "login" => fixtures::apply_login(app, scenario)?,
        "firstrun" => fixtures::apply_firstrun(app)?,
        "update" => fixtures::apply_update(app, scenario)?,
        _ => fixtures::apply_main(app, state, scenario)?,
    }
    Ok(())
}

/// Snapshots the settled UI strings just before quitting, so CI can assert on
/// real text without OCR. Never a fixture trigger.
fn quit_after(app: &AppWindow, seconds: u64, smoke_text: Option<String>) {
    let weak = app.as_weak();
    Timer::single_shot(Duration::from_secs(seconds), move || {
        if let (Some(path), Some(app)) = (smoke_text, weak.upgrade())
            && let Err(error) = std::fs::write(&path, smoke_dump(&app))
        {
            eprintln!("smoke-text write failed: {error}");
        }
        slint::quit_event_loop().expect("finish idle run");
    });
}

/// Smoke-gate text snapshot: every user-visible string the gate asserts on.
/// Update-log lines are included: since D7 the fixed "12:00:01" stamps live in
/// fixtures:: only and real runs stamp the local time, so a fixture marker in
/// the log tells a fixture leak apart from a real run.
fn smoke_dump(app: &AppWindow) -> String {
    let main = app.get_main_data();
    let update = app.get_update_data();
    let dev = app.get_dev_data();
    let mut out = [
        ("show_main", app.get_show_main().to_string()),
        ("show_login", app.get_show_login().to_string()),
        ("show_firstrun", app.get_show_firstrun().to_string()),
        ("show_init_error", app.get_show_init_error().to_string()),
        ("chrome_title", app.get_chrome_title().to_string()),
        ("brand", app.get_brand().to_string()),
        ("subtitle", app.get_subtitle().to_string()),
        ("username", app.get_username().to_string()),
        ("role", app.get_role().to_string()),
        ("launcher_label", app.get_launcher_label().to_string()),
        ("server_label", app.get_server_label().to_string()),
        ("support_label", app.get_support_label().to_string()),
        ("network_label", app.get_network_label().to_string()),
        ("update_label", app.get_update_label().to_string()),
        ("login_mode", app.get_login_mode().to_string()),
        ("login_username", app.get_login_username().to_string()),
        ("login_error", app.get_login_error().to_string()),
        ("init_error", app.get_init_error().to_string()),
        ("stats_board_error", app.get_stats_board_error().to_string()),
        ("stats_self_error", app.get_stats_self_error().to_string()),
        ("dev_server", dev.server.to_string()),
        ("dev_freeze", dev.freeze.to_string()),
        ("dev_jvm_args", dev.jvm_args.to_string()),
        ("dev_pack_url", dev.pack_url.to_string()),
        ("update_phase", update.phase.to_string()),
        ("update_patch", update.patch.to_string()),
        ("update_status", update.status_message.to_string()),
        ("update_description", update.description.to_string()),
        ("main_players", main.players.to_string()),
        ("main_ping", main.ping.to_string()),
        ("main_installed", main.installed.to_string()),
        ("main_latest", main.latest.to_string()),
        ("main_size", main.size.to_string()),
        ("main_server", main.server_address.to_string()),
        ("main_check_error", main.check_error.to_string()),
    ]
    .iter()
    .map(|(key, value)| format!("{key}={value}"))
    .collect::<Vec<_>>();
    // D7 tripwire: fixture log lines carry fixed "12:00:01" stamps while real
    // runs stamp the local time, so any fixture marker here is a real leak.
    for (index, line) in update.log.iter().enumerate() {
        out.push(format!("update_log[{index}]={} {}", line.ts, line.msg));
    }
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, String> {
        Options::parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn explicit_capture_and_test_flags_use_fixtures() {
        for args in [
            &["--state", "main"][..],
            &["--scenario", "default"],
            &["--capture-dir", "out"],
            &["--e2e", "out", "--e2e-golden", "golden"],
            &["--e2e-update-goldens"],
        ] {
            assert!(parse(args).unwrap().uses_fixtures(), "{args:?}");
        }
        if std::env::var_os(STATE_VAR).is_none() {
            assert!(!parse(&[]).unwrap().uses_fixtures());
            assert!(!parse(&["--idle-seconds", "1"]).unwrap().uses_fixtures());
        }
    }

    #[test]
    fn incomplete_or_unknown_arguments_are_refused() {
        for args in [
            &["--state"][..],
            &["--idle-seconds", "soon"],
            &["--e2e", "out"],
            &["--bogus"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
