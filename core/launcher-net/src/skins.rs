//! Skin and cape upload to the Drasl account of the signed-in player; SkinRestorer on the game
//! server pulls the textures back by player name, falling back to the Mojang skin of that name.
//!
//! Tauri-independent engine (phase 2): the shell passes snapshots; uploads and previews keep
//! their exact error strings.
use super::account::{api, client, SESSION_EXPIRED};
use base64::Engine;
use launcher_core::config::{valid_username, LauncherConfig};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;

pub const DEFAULT_SERVER: &str = "https://skins.blockfield.pro";
/// Abort text when the account changed between click and upload; shared by Tauri and native.
pub const ACCOUNT_SWITCHED: &str =
    "Аккаунт сменился до загрузки, скин не отправлен. Выберите его ещё раз."; // i18n-ignore: internal PROFILE_ERRORS lookup key
const MAX_TEXTURE_BYTES: u64 = 1024 * 1024;
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const MOJANG_PROFILES: &str = "https://api.mojang.com";
const MOJANG_SESSIONS: &str = "https://sessionserver.mojang.com";
static MOJANG_SKIN_CHECKED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn upload_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(60))
                .tcp_nodelay(true)
                .build()
                .expect("valid HTTP client")
        })
        .clone()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkinUploadResult {
    pub skin_url: Option<String>,
    pub cape_url: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkinPreview {
    /// PNG textures as `data:` URLs so the renderer needs no CSP entry per texture host.
    pub skin: Option<String>,
    pub cape: Option<String>,
    pub slim: bool,
    /// `custom` when the player has a launcher-uploaded skin, `mojang` for a licensed name, `none` for the bundled vanilla Steve otherwise.
    pub source: &'static str,
    /// A skin service did not answer, so the textures may be wrong and are worth another try.
    pub incomplete: bool,
}

/// Uploads the chosen PNGs; `None` leaves that texture untouched on the server.
///
/// `expected_player_uuid` is the account the UI showed at click time: the upload
/// aborts when another account is active now, so one account's skin can never
/// land on another account's session (an account switch between click and run).
pub async fn upload_skin(
    config: &LauncherConfig,
    expected_player_uuid: Option<&str>,
    skins_base: Option<String>,
    skin_path: Option<String>,
    cape_path: Option<String>,
    slim: bool,
) -> Result<SkinUploadResult, String> {
    if config.api_token.is_empty() || config.player_uuid.is_empty() {
        return Err(format!("{SESSION_EXPIRED}: log in again"));
    }
    check_upload_account(expected_player_uuid, &config.player_uuid)?;
    let skin = skin_path.as_deref().map(read_texture).transpose()?;
    let cape = cape_path.as_deref().map(read_texture).transpose()?;
    if skin.is_none() && cape.is_none() {
        return Err("Choose a skin or cape PNG to upload".to_string());
    }

    let base = super::account::drasl_base(skins_base.as_deref())?;
    let client = upload_client();

    let mut body = json!({ "skinModel": if slim { "slim" } else { "classic" } });
    if let Some(skin) = skin {
        body["skinBase64"] = Value::String(skin);
    }
    if let Some(cape) = cape {
        body["capeBase64"] = Value::String(cape);
    }
    let player = api(client
        .patch(format!(
            "{base}/drasl/api/v3/players/{}",
            config.player_uuid
        ))
        .bearer_auth(&config.api_token)
        .json(&body))
    .await?;
    Ok(SkinUploadResult {
        skin_url: player["skinUrl"].as_str().map(String::from),
        cape_url: player["capeUrl"].as_str().map(String::from),
    })
}

/// Resolve the textures the game server will show for this name: the launcher upload on Drasl
/// first, then the Mojang skin of the same name (mirrors SkinRestorer's fallback order).
/// Local PNG paths override the resolved textures so the preview reflects a pending upload.
pub async fn preview_skin(
    skins_base: Option<String>,
    username: String,
    skin_path: Option<String>,
    cape_path: Option<String>,
    slim: bool,
) -> Result<SkinPreview, String> {
    let username = username.trim().to_string();
    let base = super::account::drasl_base(skins_base.as_deref())?;
    let client = client();

    let mut preview = SkinPreview {
        skin: Some(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD
                .encode(include_bytes!("../../../assets/skins/steve.png"))
        )),
        cape: None,
        slim: false,
        source: "none",
        incomplete: false,
    };
    if valid_username(&username) {
        let sources = [
            (base.as_str(), base.as_str(), "custom"),
            (MOJANG_PROFILES, MOJANG_SESSIONS, "mojang"),
        ];
        apply_remote_textures(&mut preview, &client, &sources, &username).await;
    }
    if let Some(path) = skin_path.as_deref().filter(|p| !p.is_empty()) {
        preview.skin = Some(format!("data:image/png;base64,{}", read_texture(path)?));
        preview.slim = slim;
    }
    if let Some(path) = cape_path.as_deref().filter(|p| !p.is_empty()) {
        preview.cape = Some(format!("data:image/png;base64,{}", read_texture(path)?));
    }
    Ok(preview)
}

async fn apply_remote_textures(
    preview: &mut SkinPreview,
    client: &reqwest::Client,
    sources: &[(&str, &str, &'static str)],
    username: &str,
) {
    let data_url = |png: String| format!("data:image/png;base64,{png}");
    for (profiles, sessions, source) in sources {
        let found = async {
            let Some(textures) = yggdrasil_textures(client, profiles, sessions, username).await?
            else {
                return Ok(None);
            };
            let skin = fetch_png(client, textures["SKIN"]["url"].as_str()).await?;
            Ok::<_, String>(skin.map(|skin| (skin, textures)))
        };
        match found.await {
            Ok(Some((skin, textures))) => {
                preview.skin = Some(data_url(skin));
                preview.cape = match fetch_png(client, textures["CAPE"]["url"].as_str()).await {
                    Ok(cape) => cape.map(data_url),
                    Err(error) => {
                        log::warn!("Cape from {source} failed: {error}");
                        preview.incomplete = true;
                        None
                    }
                };
                preview.slim = skin_model(&textures) == "slim";
                preview.source = source;
                return;
            }
            Ok(None) => {}
            Err(error) => {
                log::warn!("Skin from {source} failed: {error}");
                preview.incomplete = true;
            }
        }
    }
}

/// Drasl's Mojang skin forwarding can't reach Mojang from the homeserver, so the launcher copies
/// the Mojang skin of the same name into a player without a skin, once per player per run.
pub async fn copy_mojang_skin(config: &LauncherConfig, skins_base: Option<String>) {
    let Ok(base) = super::account::drasl_base(skins_base.as_deref()) else {
        return;
    };
    if config.api_token.is_empty() || config.player_uuid.is_empty() {
        return;
    }
    {
        let mut checked = MOJANG_SKIN_CHECKED
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if checked.contains(&config.player_uuid) {
            return;
        }
        checked.push(config.player_uuid.clone());
    }
    // Same tokio runtime semantics as the shell's previous `tauri::async_runtime::spawn`.
    let owned = config.clone();
    tokio::spawn(async move {
        if let Err(error) = copy_mojang_textures(&base, &owned).await {
            log::warn!("Mojang skin copy for {} failed: {error}", owned.username);
        }
    });
}

async fn copy_mojang_textures(base: &str, config: &LauncherConfig) -> Result<(), String> {
    let client = client();
    let user = api(client
        .get(format!("{base}/drasl/api/v3/user"))
        .bearer_auth(&config.api_token))
    .await?;
    if !lacks_skin(&user, &config.player_uuid) {
        return Ok(());
    }
    let Some(textures) =
        yggdrasil_textures(&client, MOJANG_PROFILES, MOJANG_SESSIONS, &config.username).await?
    else {
        return Ok(());
    };
    let Some(skin_url) = textures["SKIN"]["url"].as_str() else {
        return Ok(());
    };
    let skin = fetch_png(&client, Some(skin_url))
        .await?
        .ok_or("Mojang skin download failed")?;
    let mut body = json!({ "skinBase64": skin, "skinModel": skin_model(&textures) });
    if let Ok(Some(cape)) = fetch_png(&client, textures["CAPE"]["url"].as_str()).await {
        body["capeBase64"] = Value::String(cape);
    }
    api(client
        .patch(format!(
            "{base}/drasl/api/v3/players/{}",
            config.player_uuid
        ))
        .bearer_auth(&config.api_token)
        .json(&body))
    .await?;
    Ok(())
}

fn lacks_skin(user: &Value, uuid: &str) -> bool {
    user["players"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|p| p["uuid"] == uuid && p["skinUrl"].as_str().is_none_or(str::is_empty))
}

fn skin_model(textures: &Value) -> &'static str {
    if textures["SKIN"]["metadata"]["model"] == "slim" {
        "slim"
    } else {
        "classic"
    }
}

/// `Ok(None)` when the service says there is nothing; `Err` when it could not answer.
async fn fetch(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<reqwest::Response>, reqwest::Error> {
    use reqwest::StatusCode;
    let response = client.get(url).send().await?;
    match response.status() {
        StatusCode::NO_CONTENT => Ok(None),
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => {
            response.error_for_status().map(Some)
        }
        status if status.is_client_error() => Ok(None),
        _ => response.error_for_status().map(Some),
    }
}

async fn fetch_json(client: &reqwest::Client, url: &str) -> Result<Option<Value>, String> {
    let response = fetch(client, url).await.map_err(|e| e.to_string())?;
    match response {
        Some(response) => response.json().await.map(Some).map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

/// `textures` object from a Yggdrasil-compatible session server (Drasl and Mojang share the shape).
async fn yggdrasil_textures(
    client: &reqwest::Client,
    profiles_base: &str,
    sessions_base: &str,
    username: &str,
) -> Result<Option<Value>, String> {
    let profile_url = format!("{profiles_base}/users/profiles/minecraft/{username}");
    let Some(profile) = fetch_json(client, &profile_url).await? else {
        return Ok(None);
    };
    let Some(uuid) = profile["id"].as_str() else {
        return Ok(None);
    };
    let session_url = format!("{sessions_base}/session/minecraft/profile/{uuid}");
    let session = fetch_json(client, &session_url).await?;
    Ok(session
        .as_ref()
        .and_then(|session| session["properties"].as_array())
        .and_then(|properties| properties.iter().find(|p| p["name"] == "textures"))
        .and_then(|property| property["value"].as_str())
        .and_then(textures_with_skin))
}

fn textures_with_skin(encoded: &str) -> Option<Value> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    let textures = value.get("textures")?;
    textures["SKIN"]["url"].as_str()?;
    Some(textures.clone())
}

async fn fetch_png(client: &reqwest::Client, url: Option<&str>) -> Result<Option<String>, String> {
    let Some(url) = url else {
        return Ok(None);
    };
    let Some(response) = fetch(client, url).await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let bytes = response.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_TEXTURE_BYTES || !bytes.starts_with(PNG_MAGIC) {
        return Ok(None);
    }
    Ok(Some(
        base64::engine::general_purpose::STANDARD.encode(&bytes),
    ))
}

/// The account snapshot the UI saw at click time must still be the active one; a missing
/// or empty snapshot fails closed before any file or network touch.
pub fn check_upload_account(started: Option<&str>, current_uuid: &str) -> Result<(), String> {
    match started.filter(|s| !s.is_empty()) {
        Some(started) if started == current_uuid => Ok(()),
        _ => Err(ACCOUNT_SWITCHED.to_string()),
    }
}

fn read_texture(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    let size = std::fs::metadata(path)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?
        .len();
    if size > MAX_TEXTURE_BYTES {
        return Err(format!("{} is larger than 1 MiB", path.display()));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if !bytes.starts_with(PNG_MAGIC) {
        return Err(format!("{} is not a PNG file", path.display()));
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_profile_does_not_stop_skin_fallback() {
        let encode = |textures: Value| {
            base64::engine::general_purpose::STANDARD
                .encode(json!({ "textures": textures }).to_string())
        };
        assert!(textures_with_skin(&encode(json!({}))).is_none());
        assert!(textures_with_skin("invalid").is_none());
        let textures = json!({ "SKIN": { "url": "https://textures.minecraft.net/texture/test", "metadata": { "model": "slim" } } });
        assert_eq!(
            textures_with_skin(&encode(textures.clone())),
            Some(textures)
        );
        let png = include_bytes!("../../../assets/skins/steve.png");
        assert!(png.starts_with(PNG_MAGIC));
        assert_eq!(&png[16..24], &[0, 0, 0, 64, 0, 0, 0, 64]);
    }

    #[test]
    fn textures_must_be_small_pngs() {
        let dir = std::env::temp_dir().join(format!("blockfield-skins-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("skin.png");
        std::fs::write(&png, [PNG_MAGIC, b"data"].concat()).unwrap();
        assert!(read_texture(png.to_str().unwrap())
            .unwrap()
            .starts_with("iVBOR"));
        let txt = dir.join("skin.txt");
        std::fs::write(&txt, b"not a png").unwrap();
        assert!(read_texture(txt.to_str().unwrap()).is_err());
        assert!(read_texture(dir.join("missing.png").to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copies_mojang_skin_only_into_empty_player() {
        let uuid = "5627dd98-e6be-3c21-b8a8-e92344183641";
        let user = |skin: Value| json!({ "players": [{ "uuid": uuid, "skinUrl": skin }] });
        assert!(lacks_skin(&user(Value::Null), uuid));
        assert!(!lacks_skin(&user(json!("https://skins/a.png")), uuid));
        assert!(!lacks_skin(&user(Value::Null), "other"));
        let model = |m: Value| skin_model(&json!({ "SKIN": { "metadata": { "model": m } } }));
        assert_eq!(model(json!("slim")), "slim");
        assert_eq!(model(Value::Null), "classic");
    }

    #[test]
    fn account_switch_between_click_and_run_aborts_upload() {
        assert!(check_upload_account(Some("uuid-a"), "uuid-a").is_ok());
        assert!(check_upload_account(None, "uuid-a").is_err());
        assert!(check_upload_account(Some(""), "uuid-a").is_err());
        let err = check_upload_account(Some("uuid-a"), "uuid-b").unwrap_err();
        assert_eq!(err, ACCOUNT_SWITCHED);
    }

    fn answer_with(statuses: Vec<u16>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for status in statuses {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0; 4096]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        base
    }

    #[tokio::test]
    async fn only_an_unanswered_lookup_leaves_the_preview_incomplete() {
        for (statuses, incomplete) in [
            (vec![404, 404], false),
            (vec![204, 404], false),
            (vec![503, 404], true),
            (vec![404, 429], true),
            (vec![404], true),
        ] {
            let base = answer_with(statuses.clone());
            let mut preview = SkinPreview {
                skin: None,
                cape: None,
                slim: false,
                source: "none",
                incomplete: false,
            };
            let sources = [
                (base.as_str(), base.as_str(), "custom"),
                (base.as_str(), base.as_str(), "mojang"),
            ];
            apply_remote_textures(&mut preview, &client(), &sources, "Steve").await;
            assert_eq!(preview.incomplete, incomplete, "{statuses:?}");
            assert_eq!(preview.source, "none");
        }
    }
}
