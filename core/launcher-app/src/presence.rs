//! Discord Rich Presence session, moved unchanged from `src-tauri/src/presence.rs`
//! (phase 2, no behaviour change). [`session`] takes what it needs — the shared
//! state and the pending-room store — instead of the Tauri `AppHandle`; the
//! Tauri adapter keeps `start` because `setup` runs outside any tokio runtime,
//! where `tokio::spawn` would panic and `tauri::async_runtime::spawn` is still
//! required. Accepted Discord joins go through the rooms bridge, so they store
//! the target and emit [`LauncherEvent::RoomPending`] like deep links do.

use crate::{rooms, LauncherAppState};
use launcher_core::game::GamePhase;
use launcher_core::tr;
use launcher_net::discord_ipc::Connection;
use serde_json::{json, Value};
use std::{
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;

pub const APPLICATION_ID: &str = "1548300877125779456";
const PRESENCE_STALE_MS: u64 = 60_000;
const MIN_UPDATE_INTERVAL: Duration = Duration::from_secs(4);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CONSECUTIVE_ERRORS: u8 = 3;

#[derive(Debug, PartialEq)]
enum PresenceRead {
    Fresh(Value),
    Hold,
    Absent,
}

pub fn application_id() -> String {
    std::env::var("BLOCKFIELD_DISCORD_APPLICATION_ID")
        .ok()
        .filter(|s| valid_application_id(s))
        .or_else(|| {
            option_env!("BLOCKFIELD_DISCORD_APPLICATION_ID")
                .filter(|s| valid_application_id(s))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| APPLICATION_ID.into())
}

fn valid_application_id(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

pub async fn session(state: &LauncherAppState, pending: &rooms::PendingRoom) -> io::Result<()> {
    let mut connection = Connection::connect(&application_id()).await?;
    connection
        .command("SUBSCRIBE", json!({}), Some("ACTIVITY_JOIN"))
        .await?;
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_activity = Value::Null;
    let mut last_presence: Option<(Value, Instant)> = None;
    let mut last_sent: Option<Instant> = None;
    let mut last_reply = Instant::now();
    let mut started = 0;
    let mut native_invites = false;
    let mut consecutive_errors: u8 = 0;
    loop {
        tokio::select! {
            frame = connection.next() => {
                let (op, value) = frame?;
                last_reply = Instant::now();
                match op {
                    3 => connection.send(4, &value).await?,
                    2 => return Err(io::ErrorKind::ConnectionAborted.into()),
                    1 if confirms_join_subscription(&value) => {
                        consecutive_errors = 0;
                        native_invites = true;
                        last_sent = None;
                    }
                    1 if value["evt"] == "ERROR" && value["cmd"] == "SUBSCRIBE" => {
                        log::info!("Discord client does not support native invitations; using room links");
                    }
                    1 if value["evt"] == "ERROR" => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        log::warn!("Discord rejected {} (code {})", value["cmd"], value["data"]["code"]);
                        if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                            return Err(io::Error::other("Discord rejected RPC command"));
                        }
                    }
                    1 => {
                        consecutive_errors = 0;
                        if let Some(target) = join_target(&value) {
                            if state.config.read().await.discord_presence {
                                rooms::receive_target(state, pending, &target);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ = timer.tick() => {
                if !state.config.read().await.discord_presence {
                    connection.command("SET_ACTIVITY", json!({"pid":std::process::id(),"activity":null}), None).await?;
                    return Ok(());
                }
                if last_reply.elapsed() > REPLY_TIMEOUT {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let phase = state.game.snapshot().phase;
                let config = state.config.read().await;
                let invites = config.active_profile == launcher_core::config::ClientProfile::Game;
                if phase == GamePhase::Running && started == 0 { started = now(); }
                if phase == GamePhase::Idle { started = 0; }
                let data = if phase == GamePhase::Running {
                    let read = read_presence(&config.bridge_dir(&state.app_data_dir).join("game-presence.json"));
                    resolve_presence(read, &mut last_presence, Instant::now())
                } else {
                    last_presence = None;
                    None
                };
                let mut activity = activity(phase, data.as_ref(), started, native_invites && invites);
                if !invites {
                    activity.as_object_mut().unwrap().remove("buttons");
                }
                if config.active_profile.is_workshop() && phase == GamePhase::Running {
                    activity["details"] = tr!("В мастерской", "У майстерні", "In the workshop").into();
                }
                drop(config);
                if update_due(last_sent.map(|at| at.elapsed()), activity != last_activity) {
                    connection.command("SET_ACTIVITY", json!({"pid":std::process::id(),"activity":activity}), None).await?;
                    last_activity = activity;
                    last_sent = Some(Instant::now());
                }
            }
        }
    }
}

/// `since_last` is `None` when nothing was sent yet or the activity must be sent again.
fn update_due(since_last: Option<Duration>, changed: bool) -> bool {
    since_last
        .is_none_or(|age| age >= HEARTBEAT_INTERVAL || (changed && age >= MIN_UPDATE_INTERVAL))
}

fn read_presence(path: &std::path::Path) -> PresenceRead {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return PresenceRead::Absent,
        Err(_) => return PresenceRead::Hold,
    };
    if meta.len() > 16_384 {
        return PresenceRead::Absent;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return PresenceRead::Hold;
    };
    let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
        return PresenceRead::Hold;
    };
    let Some(timestamp) = data["updatedAt"].as_i64() else {
        return PresenceRead::Hold;
    };
    if (now() * 1000).abs_diff(timestamp) < PRESENCE_STALE_MS {
        PresenceRead::Fresh(data)
    } else {
        PresenceRead::Absent
    }
}

fn resolve_presence(
    read: PresenceRead,
    cached: &mut Option<(Value, Instant)>,
    at: Instant,
) -> Option<Value> {
    match read {
        PresenceRead::Fresh(data) => {
            *cached = Some((data.clone(), at));
            Some(data)
        }
        PresenceRead::Hold => match cached {
            Some((data, saved_at))
                if at.saturating_duration_since(*saved_at)
                    < Duration::from_millis(PRESENCE_STALE_MS) =>
            {
                Some(data.clone())
            }
            _ => {
                *cached = None;
                None
            }
        },
        PresenceRead::Absent => {
            *cached = None;
            None
        }
    }
}

fn confirms_join_subscription(value: &Value) -> bool {
    value["cmd"] == "SUBSCRIBE" && value["evt"].is_null() && value["data"]["evt"] == "ACTIVITY_JOIN"
}

fn join_target(value: &Value) -> Option<String> {
    if value["cmd"] != "DISPATCH" || value["evt"] != "ACTIVITY_JOIN" {
        return None;
    }
    rooms::parse_secret(value["data"]["secret"].as_str()?)
}

fn mode_icon(mode_id: &str, mode: &str) -> Option<&'static str> {
    let normalized_id = mode_id.trim().to_ascii_lowercase();
    if !normalized_id.is_empty() {
        let icon = match normalized_id.as_str() {
            "room" | "conquest" | "capture" | "control" => Some("mode-room"),
            "campaign" => Some("mode-campaign"),
            "tdm" | "team_deathmatch" | "team-deathmatch" => Some("mode-tdm"),
            "deathmatch" | "dm" | "ffa" => Some("mode-deathmatch"),
            "snipers" | "airborne_snipers" | "airborne-snipers" | "flying_snipers"
            | "flying-snipers" => Some("mode-snipers"),
            _ => None,
        };
        if icon.is_some() {
            return icon;
        }
    }
    // i18n-ignore-start: legacy Russian and localized UK/EN Discord RPC mode name matchers
    match mode.trim() {
        "Захват точек"
        | "Захват"
        | "Захват (Casual)"
        | "Захоплення точок"
        | "Захоплення"
        | "Захоплення (Casual)"
        | "Conquest"
        | "Conquest (Casual)"
        | "Control Points" => Some("mode-room"),
        "Кампания"
        | "Кампания (Ranked)"
        | "Кампанія"
        | "Кампанія (Ranked)"
        | "Campaign"
        | "Campaign (Ranked)" => Some("mode-campaign"),
        "Командный бой" | "Командний бій" | "Team Deathmatch" | "TDM" => {
            Some("mode-tdm")
        }
        "Каждый сам за себя"
        | "Бой насмерть"
        | "Бой насмерть (DM)"
        | "Кожен сам за себе"
        | "Бій на смерть"
        | "Бій на смерть (DM)"
        | "Deathmatch"
        | "Deathmatch (DM)"
        | "Free for All" => Some("mode-deathmatch"),
        "Перелётные снайперы"
        | "Перелётный снайпер"
        | "Десантні снайпери"
        | "Десантний снайпер"
        | "Перелітні снайпери"
        | "Airborne Snipers"
        | "Airborne sniper"
        | "Flying Snipers" => Some("mode-snipers"),
        _ => None,
    }
    // i18n-ignore-end
}

fn activity(phase: GamePhase, data: Option<&Value>, started: i64, native_invites: bool) -> Value {
    let fallback = match phase {
        GamePhase::Running => tr!("В игре", "У грі", "In game"),
        GamePhase::Launching => tr!("Запускает игру", "Запускає гру", "Starting the game"),
        GamePhase::Finishing => tr!("Завершает игру", "Завершує гру", "Closing the game"),
        GamePhase::Idle => tr!("В лаунчере", "У лаунчері", "In the launcher"),
    };
    let empty = Value::Null;
    let data = data.unwrap_or(&empty);
    let details = data["state"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback);
    let mut result = json!({"type":0,"details":short(details),"instance":true,"assets":{"large_image":"blockfield","large_text":"Blockfield"}});
    if phase == GamePhase::Running {
        let mode = data["mode"].as_str().unwrap_or("");
        let mode_id = data["modeId"].as_str().unwrap_or("");
        if let Some(icon) = mode_icon(mode_id, mode) {
            result["assets"]["small_image"] = icon.into();
            let small_text = if !mode.is_empty() { mode } else { mode_id };
            if !small_text.is_empty() {
                result["assets"]["small_text"] = small_text.into();
            }
        }
    }
    let name = data["name"].as_str().unwrap_or("");
    let map = data["map"].as_str().unwrap_or("");
    let state = [name, map]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if !state.is_empty() {
        result["state"] = short(&state).into();
    }
    if started > 0 {
        result["timestamps"] = json!({"start":started});
    }
    let room_target = data["id"].as_str().filter(|id| rooms::valid_target(id));
    // Prefer the server's stable per-player inviteId so party.id and
    // secrets.join stay unchanged across lobby, room, voting and match
    // transitions instead of expiring invites.
    let invite_target = data["inviteId"]
        .as_str()
        .filter(|id| rooms::valid_target(id));
    let (party_target, joinable, party_size) = if let Some(invite_id) = invite_target {
        let server_joinable = data["serverJoinable"]
            .as_bool()
            .unwrap_or(data["joinable"] == true);
        let in_room = room_target.is_some_and(|id| id != "lobby");
        let room_players = data["players"].as_u64().filter(|&n| n > 0);
        let room_capacity = data["capacity"].as_u64();
        let server_players = data["serverPlayers"].as_u64().or(room_players).unwrap_or(1);
        let server_capacity = data["serverCapacity"]
            .as_u64()
            .or(room_capacity)
            .unwrap_or(server_players);
        let (players, capacity) = match (in_room, room_players, room_capacity) {
            (true, Some(p), Some(c)) if c >= p => (p, c),
            _ => {
                let p = server_players.max(1);
                (p, server_capacity.max(p))
            }
        };
        (
            Some(invite_id),
            native_invites && phase == GamePhase::Running && server_joinable,
            (players > 0 && capacity >= players && capacity <= 100_000)
                .then_some([players, capacity]),
        )
    } else {
        let size = match (data["players"].as_u64(), data["capacity"].as_u64()) {
            (Some(p), Some(c)) if p > 0 && c > p && c <= 100_000 => Some([p, c]),
            _ => None,
        };
        (
            room_target,
            native_invites && phase == GamePhase::Running && data["joinable"] == true,
            size,
        )
    };
    if let (true, Some(target), Some(size)) = (joinable, party_target, party_size) {
        result["party"] = json!({"id":format!("blockfield:{target}"),"size":size,"privacy":1});
        result["secrets"] = json!({"join":format!("bf1:{target}")});
    }
    // Discord custom buttons replace the native Join action in some clients.
    if result.get("secrets").is_none() {
        let url = room_target
            .map(|target| format!("https://blockfield.pro/?room={target}#rooms"))
            .unwrap_or_else(|| "https://blockfield.pro/#rooms".into());
        let label = if room_target == Some("lobby") {
            tr!("Войти в лобби", "Увійти в лобі", "Join lobby")
        } else if room_target.is_some() {
            tr!("Войти в матч", "Увійти в матч", "Join match")
        } else {
            tr!("Идущие матчи", "Поточні матчі", "Live matches")
        };
        result["buttons"] = json!([{"label":label,"url":url}]);
    }
    result
}

fn short(value: &str) -> String {
    let mut text = String::new();
    for c in value.chars().filter(|c| !c.is_control()) {
        if text.len() + c.len_utf8() > 120 {
            break;
        }
        text.push(c);
    }
    text
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mode_assets_match_server_names_and_omit_unknown_modes() {
        for (mode, icon) in [
            ("Захват точек", "mode-room"),
            ("Кампания", "mode-campaign"),
            ("Командный бой", "mode-tdm"),
            ("Каждый сам за себя", "mode-deathmatch"),
            ("Перелётные снайперы", "mode-snipers"),
            ("Захоплення (Casual)", "mode-room"),
            ("Кампанія (Ranked)", "mode-campaign"),
            ("Командний бій", "mode-tdm"),
            ("Бій на смерть (DM)", "mode-deathmatch"),
            ("Десантні снайпери", "mode-snipers"),
            ("Conquest (Casual)", "mode-room"),
            ("Campaign (Ranked)", "mode-campaign"),
            ("Team Deathmatch", "mode-tdm"),
            ("Deathmatch (DM)", "mode-deathmatch"),
            ("Airborne Snipers", "mode-snipers"),
        ] {
            let data = json!({"mode":mode});
            let value = activity(GamePhase::Running, Some(&data), 1, false);
            assert_eq!(value["assets"]["small_image"], icon);
            assert_eq!(value["assets"]["small_text"], mode);
            assert_eq!(value["assets"]["large_image"], "blockfield");
            assert!(activity(GamePhase::Idle, Some(&data), 0, false)["assets"]
                .get("small_image")
                .is_none());
        }
        for (mode_id, icon) in [
            ("conquest", "mode-room"),
            ("campaign", "mode-campaign"),
            ("tdm", "mode-tdm"),
            ("deathmatch", "mode-deathmatch"),
            ("airborne_snipers", "mode-snipers"),
        ] {
            let data = json!({"modeId": mode_id, "mode": "Custom Mode Label"});
            let value = activity(GamePhase::Running, Some(&data), 1, false);
            assert_eq!(value["assets"]["small_image"], icon);
            assert_eq!(value["assets"]["small_text"], "Custom Mode Label");
        }
        for data in [
            json!({}),
            json!({"mode":""}),
            json!({"mode":"unknown"}),
            json!({"mode":7}),
        ] {
            let value = activity(GamePhase::Running, Some(&data), 1, false);
            assert!(value["assets"].get("small_image").is_none());
            assert!(value["assets"].get("small_text").is_none());
        }
    }

    #[test]
    fn discord_subscription_reply_enables_invites() {
        let reply =
            json!({"cmd":"SUBSCRIBE","data":{"evt":"ACTIVITY_JOIN"},"evt":null,"nonce":"1"});
        let data = json!({"id":"lobby","players":1,"capacity":40,"joinable":true});
        let value = activity(
            GamePhase::Running,
            Some(&data),
            1,
            confirms_join_subscription(&reply),
        );
        assert_eq!(value["secrets"]["join"], "bf1:lobby");
        assert!(value.get("buttons").is_none());
    }

    #[test]
    fn unrelated_or_failed_replies_do_not_enable_invites() {
        for reply in [
            json!({"cmd":"SUBSCRIBE","evt":"ERROR","data":{"evt":"ACTIVITY_JOIN","code":4000}}),
            json!({"cmd":"SUBSCRIBE","evt":null,"data":{"evt":"ACTIVITY_SPECTATE"}}),
            json!({"cmd":"DISPATCH","evt":"ACTIVITY_JOIN","data":{"secret":"bf1:lobby"}}),
            json!({"cmd":"SUBSCRIBE","evt":"ACTIVITY_JOIN"}),
            json!({}),
        ] {
            assert!(!confirms_join_subscription(&reply), "{reply}");
        }
    }

    #[test]
    fn lobby_and_rooms_have_native_invites_only_while_joinable() {
        for target in ["lobby", "12345678-1234-1234-1234-123456789abc"] {
            let mut data = json!({"id":target,"state":"В лобби","name":"Лобби","players":2,"capacity":20,"joinable":true});
            let value = activity(GamePhase::Running, Some(&data), 1, true);
            assert_eq!(value["secrets"]["join"], format!("bf1:{target}"));
            assert_eq!(value["party"]["size"], json!([2, 20]));
            assert!(value.get("buttons").is_none());
            data["capacity"] = 2.into();
            assert!(activity(GamePhase::Running, Some(&data), 1, true)
                .get("secrets")
                .is_none());
            data["capacity"] = 20.into();
            data["joinable"] = false.into();
            assert!(activity(GamePhase::Running, Some(&data), 1, true)
                .get("secrets")
                .is_none());
            assert!(activity(GamePhase::Idle, Some(&data), 0, true)
                .get("secrets")
                .is_none());
        }
        assert!(activity(GamePhase::Running, None, 1, true)
            .get("secrets")
            .is_none());
    }
    #[test]
    fn only_join_dispatches_with_supported_secrets_are_accepted() {
        let mut value =
            json!({"cmd":"DISPATCH","evt":"ACTIVITY_JOIN","data":{"secret":"bf1:lobby"}});
        assert_eq!(join_target(&value), Some("lobby".into()));
        value["cmd"] = "SUBSCRIBE".into();
        assert_eq!(join_target(&value), None);
        value["cmd"] = "DISPATCH".into();
        value["data"]["secret"] = "bf1:../../evil".into();
        assert_eq!(join_target(&value), None);
    }

    #[test]
    fn stable_invite_survives_lobby_room_voting_and_match_end_transitions() {
        let player = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let room = "12345678-1234-1234-1234-123456789abc";
        let lobby = json!({
            "id": "lobby",
            "inviteId": player,
            "state": "В лобби",
            "name": "Лобби сервера",
            "players": 1,
            "capacity": 40,
            "joinable": true,
            "serverPlayers": 3,
            "serverCapacity": 40,
            "serverJoinable": true
        });
        let voting = json!({
            "id": room,
            "inviteId": player,
            "state": "голосование · игроков: 1",
            "name": "Комната 1",
            "mode": "Захват точек",
            "map": "",
            "players": 1,
            "capacity": 38,
            "joinable": true,
            "serverPlayers": 3,
            "serverCapacity": 40,
            "serverJoinable": true
        });
        let match_end = json!({
            "id": room,
            "inviteId": player,
            "state": "Степи Донбасса · матч завершён · игроков: 2",
            "name": "Комната 1",
            "mode": "Каждый сам за себя",
            "map": "Степи Донбасса",
            "players": 2,
            "capacity": 38,
            "joinable": false,
            "serverPlayers": 4,
            "serverCapacity": 40,
            "serverJoinable": true
        });
        let full_server = json!({
            "id": room,
            "inviteId": player,
            "state": "Степи Донбасса · бой · игроков: 40",
            "name": "Комната 1",
            "players": 40,
            "capacity": 40,
            "joinable": false,
            "serverPlayers": 40,
            "serverCapacity": 40,
            "serverJoinable": true
        });
        for snapshot in [&lobby, &voting, &match_end, &full_server] {
            let value = activity(GamePhase::Running, Some(snapshot), 1, true);
            assert_eq!(value["party"]["id"], format!("blockfield:{player}"));
            assert_eq!(value["secrets"]["join"], format!("bf1:{player}"));
            assert!(value.get("buttons").is_none());
        }
        assert_eq!(
            activity(GamePhase::Running, Some(&full_server), 1, true)["party"]["size"],
            json!([40, 40])
        );

        // Non-native fallback button still links to the room, not the player.
        let fallback = activity(GamePhase::Running, Some(&voting), 1, false);
        assert_eq!(
            fallback["buttons"][0]["url"],
            format!("https://blockfield.pro/?room={room}#rooms")
        );

        // Maintenance drain or leaving the server cleanly ends invites.
        let mut draining = voting.clone();
        draining["serverJoinable"] = false.into();
        assert!(activity(GamePhase::Running, Some(&draining), 1, true)
            .get("secrets")
            .is_none());
        let menu = json!({"state": "В главном меню"});
        assert!(activity(GamePhase::Running, Some(&menu), 1, true)
            .get("secrets")
            .is_none());
    }

    #[test]
    fn transient_read_miss_holds_cached_presence_until_grace_expires() {
        let t0 = Instant::now();
        let data = json!({"id": "lobby", "inviteId": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"});
        let mut cache = None;
        assert_eq!(
            resolve_presence(PresenceRead::Fresh(data.clone()), &mut cache, t0),
            Some(data.clone())
        );
        assert_eq!(
            resolve_presence(PresenceRead::Hold, &mut cache, t0 + Duration::from_secs(30)),
            Some(data)
        );
        assert_eq!(
            resolve_presence(
                PresenceRead::Hold,
                &mut cache,
                t0 + Duration::from_millis(PRESENCE_STALE_MS),
            ),
            None
        );
        assert_eq!(
            resolve_presence(PresenceRead::Fresh(json!({"state": "x"})), &mut cache, t0),
            Some(json!({"state": "x"}))
        );
        assert_eq!(resolve_presence(PresenceRead::Absent, &mut cache, t0), None);
    }

    #[test]
    fn activity_is_sent_at_first_then_on_a_change_or_a_heartbeat() {
        assert!(update_due(None, false));
        assert!(!update_due(Some(Duration::from_secs(1)), true));
        assert!(update_due(Some(MIN_UPDATE_INTERVAL), true));
        assert!(!update_due(Some(MIN_UPDATE_INTERVAL), false));
        assert!(update_due(Some(HEARTBEAT_INTERVAL), false));
    }
}
