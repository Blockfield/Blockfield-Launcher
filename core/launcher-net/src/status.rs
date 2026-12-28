//! Minecraft Server List Ping over plain TCP (std only), run on a blocking thread.
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PROTOCOL_1_20_1: i32 = 763;
const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub online: bool,
    pub rooms: Option<Vec<GameRoom>>,
    /// Site API view of the game server behind the proxy; `None` when the API is unreachable.
    pub game_available: Option<bool>,
    /// Set by the host controller while draining/workshop; implies `game_available == Some(false)`.
    pub maintenance: Option<Maintenance>,
    pub players_online: Option<u64>,
    pub players_max: Option<u64>,
    pub minecraft_version: Option<String>,
    pub motd: Option<serde_json::Value>,
    pub host: String,
    pub port: u16,
    pub region_code: String,
    pub location_name: String,
    pub server_latency_ms: Option<u64>,
    pub checked_at: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Maintenance {
    pub message: String,
    pub since: Option<u64>,
}

impl Maintenance {
    fn parse(value: &serde_json::Value) -> Option<Self> {
        if !value.is_object() {
            return None;
        }
        Some(Self {
            message: value["message"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .chars()
                .take(500)
                .collect(),
            since: value["since"].as_u64(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameRoom {
    #[serde(default)]
    pub battle: Option<RoomBattle>,
    pub id: String,
    pub name: String,
    pub mode: String,
    pub map: String,
    pub phase: String,
    pub players: u32,
    pub joinable: bool,
    /// `casual` or `ranked`; absent on older servers, which only ever ran Casual rooms.
    #[serde(default)]
    pub format: Option<String>,
    /// `open` (join now), `waiting` (queue only) or `closed` (full or campaign running).
    #[serde(default)]
    pub admission: Option<String>,
    #[serde(default)]
    pub ready: Option<RoomReady>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomReady {
    pub ready: u32,
    pub required: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomBattle {
    pub red: u32,
    pub blue: u32,
    pub points: Vec<CapturePoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturePoint {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub claiming: String,
    pub capturing: String,
    pub progress: u8,
}

impl RoomBattle {
    fn valid(&self) -> bool {
        self.points.len() <= 100
            && self.points.iter().all(|point| {
                point.id.len() <= 256
                    && point.name.len() <= 256
                    && point.progress <= 100
                    && ["RED", "BLUE", "NEUTRAL"].contains(&point.owner.as_str())
                    && ["RED", "BLUE", "NONE"].contains(&point.claiming.as_str())
                    && ["RED", "BLUE", "NONE"].contains(&point.capturing.as_str())
            })
    }
}

#[derive(Clone, Default, Deserialize)]
struct GeoLocation {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    country_code: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    city: String,
}

struct CachedLocation {
    host: String,
    checked: Instant,
    location: GeoLocation,
}

static LOCATION_CACHE: tokio::sync::Mutex<Option<CachedLocation>> =
    tokio::sync::Mutex::const_new(None);

pub async fn locate(host: &str, port: u16) -> (String, String) {
    let mut cache = LOCATION_CACHE.lock().await;
    if let Some(entry) = cache.as_ref() {
        let ttl = if entry.location.success { 86_400 } else { 300 };
        if entry.host == host && entry.checked.elapsed().as_secs() < ttl {
            return location_labels(&entry.location);
        }
    }
    let target = (host.to_string(), port);
    let address = tokio::task::spawn_blocking(move || {
        (target.0.as_str(), target.1)
            .to_socket_addrs()
            .ok()?
            .map(|addr| addr.ip())
            .find(|ip| public_address(*ip))
    })
    .await
    .ok()
    .flatten();
    let location = match address {
        Some(ip) => async {
            reqwest::Client::builder()
                .timeout(TIMEOUT)
                .build()
                .ok()?
                .get(format!("https://ipwho.is/{ip}"))
                .query(&[("fields", "success,country_code,country,city")])
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?
                .json::<GeoLocation>()
                .await
                .ok()
        }
        .await
        .unwrap_or_default(),
        None => GeoLocation::default(),
    };
    let labels = location_labels(&location);
    *cache = Some(CachedLocation {
        host: host.to_string(),
        checked: Instant::now(),
        location,
    });
    labels
}

fn public_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_broadcast()
                && !ip.is_documentation()
        }
        std::net::IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map(|ip| public_address(ip.into()))
            .unwrap_or_else(|| {
                !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_unique_local()
                    && !ip.is_unicast_link_local()
                    && !ip.is_multicast()
            }),
    }
}

fn location_labels(location: &GeoLocation) -> (String, String) {
    if !location.success
        || location.country_code.len() != 2
        || !location
            .country_code
            .bytes()
            .all(|b| b.is_ascii_alphabetic())
    {
        return (String::new(), String::new());
    }
    let name = [&location.city, &location.country]
        .into_iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    (location.country_code.to_uppercase(), name)
}

pub fn split_host_port(target: &str) -> (String, u16) {
    let raknet = target.strip_prefix("raknet;");
    let target = raknet.unwrap_or(target);
    let (host, port) = match target.rsplit_once(':') {
        _ if target
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok() =>
        {
            (target.to_string(), 25565)
        }
        Some((host, port)) if !host.is_empty() => (host.to_string(), port.parse().unwrap_or(25565)),
        _ => (target.to_string(), 25565),
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    // Status uses TCP SLP; Blockfield's RakNet UDP listener has a separate port.
    (host, if raknet.is_some() { 25565 } else { port })
}

fn offline(host: &str, port: u16) -> ServerStatus {
    let checked_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    ServerStatus {
        online: false,
        rooms: None,
        game_available: None,
        maintenance: None,
        players_online: None,
        players_max: None,
        minecraft_version: None,
        motd: None,
        host: host.to_string(),
        port,
        region_code: String::new(),
        location_name: String::new(),
        server_latency_ms: None,
        checked_at,
    }
}

/// Reachability and latency over the game's own RakNet port; it reports no player count.
pub fn raknet_ping(host: &str, port: u16) -> ServerStatus {
    let started = Instant::now();
    let online = crate::tcp_fallback::raknet_reachable(host, port);
    ServerStatus {
        online,
        server_latency_ms: online.then(|| started.elapsed().as_millis() as u64),
        ..offline(host, port)
    }
}

pub fn ping(host: &str, port: u16) -> ServerStatus {
    let offline = offline(host, port);
    match query(host, port) {
        Ok((json, latency)) => ServerStatus {
            online: true,
            players_online: json["players"]["online"].as_u64(),
            players_max: json["players"]["max"].as_u64(),
            minecraft_version: json["version"]["name"].as_str().map(str::to_string),
            motd: Some(json["description"].clone()),
            server_latency_ms: Some(latency),
            ..offline
        },
        Err(error) => {
            log::info!("Server ping {host}:{port} failed: {error}");
            offline
        }
    }
}

/// Connects to the first address that answers, so one dead address does not hide the server.
fn connect_first(addresses: impl Iterator<Item = SocketAddr>) -> Result<TcpStream, String> {
    let mut failure = "no address".to_string();
    for address in addresses {
        match TcpStream::connect_timeout(&address, TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => failure = format!("{address}: {error}"),
        }
    }
    Err(failure)
}

fn query(host: &str, port: u16) -> Result<(serde_json::Value, u64), String> {
    let addresses = (host, port).to_socket_addrs().map_err(|e| e.to_string())?;
    let mut stream = connect_first(addresses)?;
    stream.set_read_timeout(Some(TIMEOUT)).ok();
    stream.set_write_timeout(Some(TIMEOUT)).ok();
    // Avoid Nagle + Delayed ACK stalls (40–200 ms) between handshake, status and ping packets.
    stream.set_nodelay(true).ok();

    let mut handshake = vec![0x00];
    write_varint(&mut handshake, PROTOCOL_1_20_1);
    write_varint(&mut handshake, host.len() as i32);
    handshake.extend_from_slice(host.as_bytes());
    handshake.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut handshake, 1);
    write_packet(&mut stream, &handshake)?;

    let started = Instant::now();
    write_packet(&mut stream, &[0x00])?;
    let response = read_packet(&mut stream)?;
    let status_latency = started.elapsed().as_millis() as u64;

    let mut cursor = 0;
    let packet_id = read_varint(&response, &mut cursor)?;
    if packet_id != 0 {
        return Err(format!("unexpected packet id {packet_id}"));
    }
    let len = read_varint(&response, &mut cursor)? as usize;
    let json = response
        .get(cursor..cursor + len)
        .ok_or("truncated status json")?;
    let json = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let latency = slp_ping_rtt(&mut stream).unwrap_or(status_latency);
    Ok((json, latency))
}

/// Measure pure RTT with the Minecraft SLP Ping/Pong (`0x01`) packet on the warm TCP stream.
fn slp_ping_rtt(stream: &mut TcpStream) -> Option<u64> {
    stream.set_read_timeout(Some(Duration::from_secs(1))).ok();
    let token = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let mut ping = [0u8; 9];
    ping[0] = 0x01;
    ping[1..].copy_from_slice(&token.to_be_bytes());
    let started = Instant::now();
    write_packet(stream, &ping).ok()?;
    let pong = read_packet(stream).ok()?;
    let rtt = started.elapsed().as_millis() as u64;
    let mut cursor = 0;
    let packet_id = read_varint(&pong, &mut cursor).ok()?;
    if packet_id != 1 || pong.get(cursor..cursor + 8) != Some(&ping[1..]) {
        return None;
    }
    Some(rtt)
}

fn write_packet(stream: &mut TcpStream, payload: &[u8]) -> Result<(), String> {
    let mut packet = Vec::with_capacity(payload.len() + 5);
    write_varint(&mut packet, payload.len() as i32);
    packet.extend_from_slice(payload);
    stream.write_all(&packet).map_err(|e| e.to_string())
}

fn read_packet(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut length = 0i32;
    for shift in (0..35).step_by(7) {
        let mut byte = [0u8];
        stream.read_exact(&mut byte).map_err(|e| e.to_string())?;
        length |= i32::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
    }
    if !(1..=1 << 20).contains(&length) {
        return Err(format!("bad packet length {length}"));
    }
    let mut payload = vec![0u8; length as usize];
    stream.read_exact(&mut payload).map_err(|e| e.to_string())?;
    Ok(payload)
}

fn write_varint(out: &mut Vec<u8>, mut value: i32) {
    loop {
        let byte = (value & 0x7f) as u8;
        value = ((value as u32) >> 7) as i32;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn read_varint(data: &[u8], cursor: &mut usize) -> Result<i32, String> {
    let mut value = 0i32;
    for shift in (0..35).step_by(7) {
        let byte = *data.get(*cursor).ok_or("truncated varint")?;
        *cursor += 1;
        value |= i32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("varint too long".to_string())
}

/// Rooms come from the site API because the proxy answers pings even while the game server is down.
pub async fn fetch_rooms(base: &str) -> Option<RoomsResponse> {
    let value = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .ok()?
        // The site redirects to CP with the query kept; CP localizes the maintenance text.
        .get(format!(
            "{base}/api/rooms?lang={}",
            launcher_core::i18n::current().code()
        ))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<serde_json::Value>()
        .await
        .ok()?;
    rooms_response(&value)
}

const CONTENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Fetch remote CMS `content.json` from the pack host; returns `None` on network, HTTP, or JSON errors.
pub async fn fetch_content(base: &str) -> Option<serde_json::Value> {
    let url = format!("{}/content.json", base.trim_end_matches('/'));
    let response = reqwest::Client::builder()
        .timeout(CONTENT_TIMEOUT)
        .build()
        .ok()?
        .get(url)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<serde_json::Value>().await.ok()
}

const STATS_TIMEOUT: Duration = Duration::from_secs(5);
const STATS_QUERY_KEYS: [&str; 6] = ["mode", "period", "season", "sort", "limit", "page"];

/// Lowercase dashed UUID, the only player identifier the public site and stats API take.
pub fn valid_player_uuid(uuid: &str) -> bool {
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// Only the public read endpoints; the player segment must be a lowercase dashed UUID.
fn valid_stats_path(path: &str) -> bool {
    match path.strip_prefix("players/") {
        Some(uuid) => valid_player_uuid(uuid),
        None => matches!(path, "leaderboard" | "seasons"),
    }
}

/// Public control-plane reads; stats are anonymous under `/public/*` (CP SPEC §4).
pub const STATS_API_URL: &str = "https://cp.blockfield.pro";

/// Stats are read from the control-plane API, independent of the game server. Only an
/// unknown player is `Ok(None)`; every other non-2xx, including a route 404, is an error.
pub async fn fetch_stats(
    base: &str,
    path: &str,
    query: &std::collections::BTreeMap<String, String>,
) -> Result<Option<serde_json::Value>, String> {
    if !valid_stats_path(path)
        || query
            .keys()
            .any(|k| !STATS_QUERY_KEYS.contains(&k.as_str()))
    {
        return Err(format!("Invalid stats request: {path}"));
    }
    let response = reqwest::Client::builder()
        .timeout(STATS_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?
        .get(format!("{base}/public/{path}"))
        .query(query)
        .send()
        .await
        .map_err(|e| format!("Stats API unavailable: {e}"))?;
    let status = response.status();
    let body = response.json::<serde_json::Value>().await;
    if status.is_success() {
        return body
            .map(Some)
            .map_err(|e| format!("Invalid stats response: {e}"));
    }
    // CP problems are `{"error": "<code>"}`; proxies in front of it may answer with HTML.
    let code = body
        .ok()
        .and_then(|value| value["error"].as_str().map(str::to_string));
    if status == reqwest::StatusCode::NOT_FOUND && code.as_deref() == Some("player_not_found") {
        return Ok(None);
    }
    Err(match code {
        Some(code) => format!("Stats API: {status} ({code})"),
        None => format!("Stats API: {status}"),
    })
}

pub type RoomsResponse = (bool, Vec<GameRoom>, Option<Maintenance>);

fn rooms_response(value: &serde_json::Value) -> Option<RoomsResponse> {
    let available = value["available"].as_bool()?;
    if let Some(maintenance) = Maintenance::parse(&value["maintenance"]) {
        return Some((false, Vec::new(), Some(maintenance)));
    }
    if !available {
        return Some((false, Vec::new(), None));
    }
    room_snapshot(value).map(|rooms| (true, rooms, None))
}

fn room_snapshot(value: &serde_json::Value) -> Option<Vec<GameRoom>> {
    let checked = value["checkedAt"].as_u64()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    if now.abs_diff(checked) > 30_000 || !value["rooms"].is_array() {
        return None;
    }
    let rooms: Vec<GameRoom> = serde_json::from_value(value["rooms"].clone()).ok()?;
    if rooms.len() > 100
        || rooms.iter().any(|room| {
            room.battle.as_ref().is_some_and(|battle| !battle.valid())
                || !launcher_core::rooms::valid_id(&room.id)
                || !["IDLE", "VOTING", "PREPARING", "GAME", "MATCH_END"]
                    .contains(&room.phase.as_str())
                || room.name.is_empty()
                || room.name.len() > 256
                || room.mode.len() > 256
                || room.map.len() > 256
                || room
                    .format
                    .as_deref()
                    .is_some_and(|f| !["casual", "ranked"].contains(&f))
                || room
                    .admission
                    .as_deref()
                    .is_some_and(|a| !["open", "waiting", "closed"].contains(&a))
        })
    {
        return None;
    }
    Some(rooms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_and_malformed_rooms_are_unavailable() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut json = serde_json::json!({"available": true, "checkedAt": now, "rooms": []});
        assert_eq!(
            rooms_response(&json).map(|(up, rooms, m)| (up, rooms.len(), m)),
            Some((true, 0, None))
        );
        json["rooms"] = serde_json::json!([null]);
        assert!(rooms_response(&json).is_none());
        json["rooms"] = serde_json::json!([]);
        json["checkedAt"] = serde_json::json!(now - 60_000);
        assert!(rooms_response(&json).is_none());
        json["available"] = serde_json::json!(false);
        assert_eq!(
            rooms_response(&json).map(|(up, rooms, m)| (up, rooms.len(), m)),
            Some((false, 0, None))
        );
        assert!(rooms_response(&serde_json::json!({"rooms": []})).is_none());
    }

    #[test]
    fn maintenance_is_passed_through_and_forces_unavailable() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let room = serde_json::json!({"id": "12345678-1234-1234-1234-123456789abc", "name": "Лобби", "mode": "", "map": "", "phase": "IDLE", "players": 1, "joinable": true});
        let mut json = serde_json::json!({"available": false, "checkedAt": now, "rooms": [], "lobby": room, "maintenance": {"message": "  Карта обновляется  ", "since": 1_700_000_000_000u64}});
        let summary = |json: &serde_json::Value| {
            rooms_response(json).map(|(up, rooms, m)| (up, rooms.len(), m))
        };
        assert_eq!(
            summary(&json),
            Some((
                false,
                0,
                Some(Maintenance {
                    message: "Карта обновляется".into(),
                    since: Some(1_700_000_000_000)
                })
            ))
        );

        json["available"] = serde_json::json!(true);
        json["rooms"] = serde_json::json!([room]);
        json["maintenance"] = serde_json::json!({"message": "x".repeat(2_000), "since": "soon"});
        let (up, rooms, maintenance) = rooms_response(&json).unwrap();
        let maintenance = maintenance.unwrap();
        assert!(!up && rooms.is_empty());
        assert_eq!((maintenance.message.len(), maintenance.since), (500, None));

        json["maintenance"] = serde_json::json!({"message": 42});
        assert_eq!(
            summary(&json).and_then(|(_, _, m)| m).map(|m| m.message),
            Some(String::new())
        );
        json["maintenance"] = serde_json::Value::Null;
        assert_eq!(summary(&json), Some((true, 1, None)));
    }

    #[test]
    fn rooms_with_extended_fields_are_accepted() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut json = serde_json::json!({"available": true, "checkedAt": now, "rooms": [{
            "id": "12345678-1234-1234-1234-123456789abc", "name": "Комната 1", "mode": "Захват точек",
            "map": "Город", "phase": "PREPARING", "players": 4, "joinable": true,
            "capacity": 16, "format": "ranked", "admission": "open", "round": 2,
            "front": {"index": 1, "length": 3}, "ready": {"ready": 3, "required": 4}, "reserved": 2
        }]});
        let (up, rooms, maintenance) = rooms_response(&json).unwrap();
        assert!(up && maintenance.is_none());
        assert_eq!(rooms[0].players, 4);
        assert_eq!(rooms[0].format.as_deref(), Some("ranked"));
        assert_eq!(rooms[0].admission.as_deref(), Some("open"));
        let ready = rooms[0].ready.as_ref().unwrap();
        assert_eq!((ready.ready, ready.required), (3, 4));

        json["rooms"][0]["format"] = serde_json::json!("5v5");
        assert!(rooms_response(&json).is_none());
        json["rooms"][0]["format"] = serde_json::json!("ranked");
        json["rooms"][0]["admission"] = serde_json::json!("OPEN");
        assert!(rooms_response(&json).is_none());
    }

    #[test]
    fn only_dashed_lowercase_uuids_open_player_pages() {
        assert!(valid_player_uuid("f3e1b9a6-2270-3dee-8782-b7cdd8519efe"));
        for bad in [
            "",
            "NetherG",
            "F3E1B9A6-2270-3DEE-8782-B7CDD8519EFE",
            "f3e1b9a6_2270_3dee_8782_b7cdd8519efe",
            "f3e1b9a622703dee8782b7cdd8519efe",
            "https://blockfield.pro/players/f3e1b9a6-2270-3dee-8782-b7cdd8519efe",
        ] {
            assert!(!valid_player_uuid(bad), "{bad}");
        }
    }

    async fn serve_stats(
        responses: Vec<(String, String, String)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (status, path, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut chunk = [0; 4096];
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&chunk[..read]);
                }
                let line = String::from_utf8_lossy(&request);
                assert!(line.starts_with(&format!("GET /public/{path}")), "{line}");
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(body.as_bytes()).await.unwrap();
            }
        });
        (base, server)
    }

    #[tokio::test]
    async fn stats_leaderboard_uses_public_route() {
        let (base, server) = serve_stats(vec![
            (
                "200 OK".to_string(),
                "leaderboard".to_string(),
                r#"{"schemaVersion":1,"page":1,"limit":25,"total":0,"players":[]}"#.to_string(),
            ),
            (
                "401 Unauthorized".to_string(),
                "leaderboard".to_string(),
                r#"{"error":"unauthorized"}"#.to_string(),
            ),
        ])
        .await;
        let query = std::collections::BTreeMap::from([("season".to_string(), "s2".to_string())]);
        let board = fetch_stats(&base, "leaderboard", &query)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(board["schemaVersion"], 1);
        assert_eq!(board["total"], 0);
        assert_eq!(
            fetch_stats(&base, "leaderboard", &std::collections::BTreeMap::new()).await,
            Err("Stats API: 401 Unauthorized (unauthorized)".to_string())
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stats_seasons_use_public_route() {
        let (base, server) = serve_stats(vec![
            (
                "200 OK".to_string(),
                "seasons".to_string(),
                r#"{"schemaVersion":1,"current":"s3","seasons":[]}"#.to_string(),
            ),
            (
                "404 Not Found".to_string(),
                "seasons".to_string(),
                r#"{"error":"not_found"}"#.to_string(),
            ),
            (
                "200 OK".to_string(),
                "seasons".to_string(),
                "not json".to_string(),
            ),
        ])
        .await;
        let none = std::collections::BTreeMap::new();
        let seasons = fetch_stats(&base, "seasons", &none).await.unwrap().unwrap();
        assert_eq!(seasons["current"], "s3");
        assert_eq!(
            fetch_stats(&base, "seasons", &none).await,
            Err("Stats API: 404 Not Found (not_found)".to_string())
        );
        assert!(fetch_stats(&base, "seasons", &none)
            .await
            .unwrap_err()
            .starts_with("Invalid stats response"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stats_player_uses_public_route() {
        let player = "players/f3e1b9a6-2270-3dee-8782-b7cdd8519efe";
        let (base, server) = serve_stats(vec![
            (
                "200 OK".to_string(),
                player.to_string(),
                r#"{"schemaVersion":1,"profile":{"uuid":"f3e1b9a6-2270-3dee-8782-b7cdd8519efe","name":"Steve","lastSeen":1},"totals":null,"classes":[],"campaigns":{"completed":0,"wins":null},"history":[],"mmr":null,"ratingHistory":[]}"#.to_string(),
            ),
            (
                "404 Not Found".to_string(),
                player.to_string(),
                r#"{"error":"player_not_found"}"#.to_string(),
            ),
            (
                "503 Service Unavailable".to_string(),
                player.to_string(),
                "<html>busy</html>".to_string(),
            ),
        ])
        .await;
        let query = std::collections::BTreeMap::from([("season".to_string(), "s2".to_string())]);
        let profile = fetch_stats(&base, player, &query).await.unwrap().unwrap();
        assert_eq!(
            profile["profile"]["name"],
            serde_json::Value::String("Steve".to_string())
        );
        assert_eq!(fetch_stats(&base, player, &query).await, Ok(None));
        assert_eq!(
            fetch_stats(&base, player, &std::collections::BTreeMap::new()).await,
            Err("Stats API: 503 Service Unavailable".to_string())
        );
        server.await.unwrap();
    }

    #[test]
    fn stats_paths_are_limited_to_public_read_endpoints() {
        for path in [
            "leaderboard",
            "seasons",
            "players/f3e1b9a6-2270-3dee-8782-b7cdd8519efe",
        ] {
            assert!(valid_stats_path(path), "{path}");
        }
        for path in [
            "",
            "players/",
            "players/F3E1B9A6-2270-3DEE-8782-B7CDD8519EFE",
            "players/f3e1b9a622703dee8782b7cdd8519efe",
            "players/f3e1b9a6-2270-3dee-8782-b7cdd8519ef",
            "players/f3e1b9a6-2270-3dee-8782-b7cdd8519efe/x",
            "players/../../admin/xxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "leaderboard/../ingest",
            "ingest",
        ] {
            assert!(!valid_stats_path(path), "{path}");
        }
    }

    #[test]
    fn location_errors_and_private_addresses_do_not_produce_a_region() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "::1",
            "fc00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!public_address(ip.parse().unwrap()));
        }
        assert!(public_address("8.8.8.8".parse().unwrap()));
        assert_eq!(
            location_labels(&GeoLocation::default()),
            (String::new(), String::new())
        );
        let location: GeoLocation = serde_json::from_value(serde_json::json!({"success": true, "country_code": "ua", "country": "Ukraine", "city": "Kyiv"})).unwrap();
        assert_eq!(
            location_labels(&location),
            ("UA".into(), "Kyiv, Ukraine".into())
        );
    }

    #[test]
    fn varint_roundtrip_and_host_port_split() {
        for value in [0, 1, 127, 128, 300, PROTOCOL_1_20_1, i32::MAX] {
            let mut buf = Vec::new();
            write_varint(&mut buf, value);
            let mut cursor = 0;
            assert_eq!(read_varint(&buf, &mut cursor).unwrap(), value);
            assert_eq!(cursor, buf.len());
        }
        assert_eq!(
            split_host_port("mc.example:25566"),
            ("mc.example".into(), 25566)
        );
        assert_eq!(split_host_port("mc.example"), ("mc.example".into(), 25565));
        assert_eq!(
            split_host_port("raknet;mc.example:25566"),
            ("mc.example".into(), 25565)
        );
        assert_eq!(
            split_host_port("raknet;mc.example"),
            ("mc.example".into(), 25565)
        );
        assert_eq!(split_host_port("raknet;[::1]:25566"), ("::1".into(), 25565));
        assert_eq!(split_host_port("[::1]"), ("::1".into(), 25565));
        assert_eq!(split_host_port("[::1]:25567"), ("::1".into(), 25567));
        assert_eq!(split_host_port("raknet;[::1]"), ("::1".into(), 25565));
    }

    #[test]
    fn slp_ping_uses_ping_pong_rtt_and_falls_back_when_closed_after_status() {
        use std::net::TcpListener;

        fn serve_once(answer_pong: bool) -> (u16, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _handshake = read_packet(&mut stream).unwrap();
                let _status_req = read_packet(&mut stream).unwrap();
                if answer_pong {
                    // Simulate slow status JSON assembly; Ping/Pong must stay fast.
                    std::thread::sleep(Duration::from_millis(60));
                }
                let body = br#"{"players":{"online":5,"max":100},"version":{"name":"1.21.1"},"description":"ok"}"#;
                let mut payload = vec![0x00];
                write_varint(&mut payload, body.len() as i32);
                payload.extend_from_slice(body);
                write_packet(&mut stream, &payload).unwrap();
                if answer_pong {
                    let ping = read_packet(&mut stream).unwrap();
                    assert_eq!(ping.len(), 9);
                    assert_eq!(ping[0], 0x01);
                    write_packet(&mut stream, &ping).unwrap();
                }
            });
            (port, handle)
        }

        let (port, server) = serve_once(true);
        let status = ping("127.0.0.1", port);
        server.join().unwrap();
        assert!(status.online);
        assert_eq!(status.players_online, Some(5));
        assert!(
            status.server_latency_ms.unwrap() < 50,
            "ping/pong RTT must ignore slow status response, got {:?}",
            status.server_latency_ms
        );

        let (port, server) = serve_once(false);
        let status = ping("127.0.0.1", port);
        server.join().unwrap();
        assert!(status.online);
        assert!(status.server_latency_ms.is_some());
    }

    #[test]
    fn a_dead_first_address_does_not_hide_the_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let alive = listener.local_addr().unwrap();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = closed.local_addr().unwrap();
        drop(closed);

        let stream = connect_first([dead, alive].into_iter()).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), alive);
        assert!(connect_first([dead].into_iter()).is_err());
        assert!(connect_first(std::iter::empty()).is_err());
    }
}
