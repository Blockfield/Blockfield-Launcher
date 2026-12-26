//! A game started ahead of Play. It loads without a window (`BLOCKFIELD_STANDBY=1`) and waits
//! for a line on stdin; a closed stdin makes it quit, so it never outlives the launcher.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};

/// Everything a game process is started with. A waiting game may only replace a fresh start
/// when both would have been started exactly the same way.
#[derive(Clone, PartialEq, Eq)]
pub struct GameSpec {
    pub java: String,
    pub args: Vec<String>,
    pub env: Vec<(&'static str, OsString)>,
    pub game_dir: PathBuf,
    pub pack_hash: String,
}

impl GameSpec {
    pub fn command(&self) -> Command {
        let mut command = crate::host_env::command(&self.java);
        command
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .args(&self.args)
            .current_dir(&self.game_dir);
        command
    }
}

pub struct StandbyGame {
    child: Child,
    orders: ChildStdin,
    spec: GameSpec,
}

impl StandbyGame {
    pub fn spawn(spec: GameSpec, output: std::fs::File) -> std::io::Result<Self> {
        let mut child = spec
            .command()
            .env("BLOCKFIELD_STANDBY", "1")
            .stdin(Stdio::piped())
            .stdout(output.try_clone()?)
            .stderr(output)
            .spawn()?;
        let orders = child.stdin.take().expect("stdin was piped");
        Ok(Self {
            child,
            orders,
            spec,
        })
    }

    /// Shows the game and lets it join, or stops it when it cannot stand in for `spec`.
    pub fn play(mut self, spec: &GameSpec) -> Option<Child> {
        let alive = matches!(self.child.try_wait(), Ok(None));
        if alive && self.spec == *spec && self.orders.write_all(b"play\n").is_ok() {
            return Some(self.child);
        }
        self.stop();
        None
    }

    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Memory the system can still hand out, without counting swap.
#[cfg(windows)]
pub fn available_memory_mb() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys / 1024 / 1024)
}

#[cfg(not(windows))]
pub fn available_memory_mb() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = meminfo.lines().find_map(|line| {
        line.strip_prefix("MemAvailable:")?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
    })?;
    Some(kb / 1024)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn waiting_game(script: &str, dir: &std::path::Path) -> StandbyGame {
        std::fs::create_dir_all(dir).unwrap();
        let output = std::fs::File::create(dir.join("game.log")).unwrap();
        StandbyGame::spawn(spec(script, dir), output).unwrap()
    }

    fn spec(script: &str, dir: &std::path::Path) -> GameSpec {
        GameSpec {
            java: "sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![("BLOCKFIELD_SERVER", "play.example:1".into())],
            game_dir: dir.to_path_buf(),
            pack_hash: "hash".into(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bf-standby-{name}-{}", std::process::id()))
    }

    const ECHO_ORDER: &str = r#"read order; echo "$BLOCKFIELD_STANDBY $order""#;

    #[test]
    fn play_reaches_a_game_started_the_same_way() {
        let dir = temp_dir("play");
        let mut child = waiting_game(ECHO_ORDER, &dir)
            .play(&spec(ECHO_ORDER, &dir))
            .expect("the waiting game stands in");
        assert!(child.wait().unwrap().success());
        let log = std::fs::read_to_string(dir.join("game.log")).unwrap();
        assert_eq!(log, "1 play\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_game_for_another_server_or_pack_is_stopped() {
        let dir = temp_dir("mismatch");
        let mut other_server = spec(ECHO_ORDER, &dir);
        other_server.env[0].1 = "play.example:2".into();
        let mut other_pack = spec(ECHO_ORDER, &dir);
        other_pack.pack_hash = "newer".into();
        for wanted in [other_server, other_pack] {
            assert!(waiting_game(ECHO_ORDER, &dir).play(&wanted).is_none());
        }
        let log = std::fs::read_to_string(dir.join("game.log")).unwrap();
        assert_eq!(log, "", "a stopped game never sees the order");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_game_that_already_died_does_not_stand_in() {
        let dir = temp_dir("dead");
        let mut game = waiting_game("exit 1", &dir);
        game.child.wait().unwrap();
        assert!(game.play(&spec("exit 1", &dir)).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
