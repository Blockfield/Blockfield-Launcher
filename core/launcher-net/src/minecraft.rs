use crate::account::GameIdentity;
use crate::download::Downloader;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

fn parallel_workers(items: usize) -> usize {
    if items <= 1 {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(items)
        .min(16)
}

/// Status notices `(phase, message, cancelable)`; the shell emits each as
/// today's exact `launcher://status` payload.
pub type StatusSink = Arc<dyn Fn(&'static str, &str, bool) + Send + Sync>;

/// No-op [`StatusSink`] for contexts without a shell event bus.
pub fn noop_status_sink() -> StatusSink {
    Arc::new(|_, _, _| {})
}

// Runtime first (dotenvy for local dev), then compile-time (CI build), then hardcoded.
fn version_manifest_url() -> String {
    std::env::var("BLOCKFIELD_MOJANG_MANIFEST_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| option_env!("BLOCKFIELD_MOJANG_MANIFEST_URL").map(String::from))
        .unwrap_or_else(|| {
            "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json".to_string()
        })
}

fn asset_base_url() -> String {
    std::env::var("BLOCKFIELD_MOJANG_ASSET_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| option_env!("BLOCKFIELD_MOJANG_ASSET_BASE_URL").map(String::from))
        .unwrap_or_else(|| "https://resources.download.minecraft.net".to_string())
}

fn fabric_meta_url() -> String {
    std::env::var("BLOCKFIELD_FABRIC_META_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| option_env!("BLOCKFIELD_FABRIC_META_URL").map(String::from))
        .unwrap_or_else(|| "https://meta.fabricmc.net".to_string())
        .trim_end_matches('/')
        .to_string()
}

fn launcher_name() -> String {
    std::env::var("BLOCKFIELD_LAUNCHER_NAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| option_env!("BLOCKFIELD_LAUNCHER_NAME").map(String::from))
        .unwrap_or_else(|| "BlockfieldLauncher".to_string())
}

#[derive(Debug, Clone)]
struct Artifact {
    path: String,
    url: String,
    size: u64,
    /// Trusted checksum from the version metadata (Mojang ships SHA-1 for every
    /// library, the client jar and every asset object). `None` only for Fabric
    /// maven coordinates, which carry no hash.
    sha1: Option<String>,
}

/// Version id in the Fabric launch profile, e.g. `fabric-loader-0.19.3-1.21.1`.
pub fn loader_version_id(minecraft: &str, loader: &str) -> String {
    format!("fabric-loader-{loader}-{minecraft}")
}

pub fn find_loader_version_id(game_dir: &Path) -> Option<String> {
    let versions_dir = game_dir.join("versions");
    let entries = std::fs::read_dir(versions_dir).ok()?;

    entries.filter_map(Result::ok).find_map(|entry| {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("fabric-loader-") {
            return None;
        }

        let json = entry.path().join(format!("{name}.json"));
        json.exists().then_some(name)
    })
}

pub fn loader_profile_exists(game_dir: &Path, loader_version_id: &str) -> bool {
    version_json_path(game_dir, loader_version_id).exists()
}

/// A profile that exists but does not parse (killed launcher mid-download) must
/// be re-fetched, not accepted: every later update would fail on the same file.
pub fn loader_profile_valid(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    json.get("mainClass")
        .and_then(Value::as_str)
        .is_some_and(|main| !main.is_empty())
}

/// Fabric ships no installer: the launch profile is a plain version json served by the meta API.
pub async fn ensure_loader_profile(
    game_dir: &Path,
    minecraft: &str,
    loader: &str,
) -> Result<(), String> {
    let id = loader_version_id(minecraft, loader);
    let path = version_json_path(game_dir, &id);
    if loader_profile_valid(&path) {
        return Ok(());
    }
    let url = format!(
        "{}/v2/versions/loader/{minecraft}/{loader}/profile/json",
        fabric_meta_url()
    );
    download_text_to(&url, &path).await
}

/// Readiness probe over every runtime artifact; markers staged along the way
/// flush to disk once at the end (see flush_runtime_caches).
pub fn has_launch_dependencies(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> bool {
    let ok = has_launch_dependencies_inner(game_dir, minecraft_version, loader_version_id);
    flush_runtime_caches();
    ok
}

fn has_launch_dependencies_inner(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> bool {
    let vanilla_json_path = version_json_path(game_dir, minecraft_version);
    let vanilla_json = match read_json_file(&vanilla_json_path) {
        Ok(json) => json,
        Err(_) => return false,
    };

    if !version_jar_ready(game_dir, minecraft_version, &vanilla_json) {
        return false;
    }

    let (mut all_libs, native_libraries) = collect_library_artifacts(&vanilla_json);
    let mut all_natives = native_libraries;

    if let Some(loader_version_id) = loader_version_id {
        let loader_json_path = version_json_path(game_dir, loader_version_id);
        let loader_json = match read_json_file(&loader_json_path) {
            Ok(json) => json,
            Err(_) => return false,
        };
        if !loader_json
            .get("mainClass")
            .and_then(Value::as_str)
            .is_some_and(|main| !main.is_empty())
        {
            return false;
        }
        let (mut l_libs, mut l_natives) = collect_library_artifacts(&loader_json);
        all_libs.append(&mut l_libs);
        all_natives.append(&mut l_natives);
    }

    let libs_root = game_dir.join("libraries");
    let combined_libs: Vec<Artifact> = dedupe_artifacts(
        all_libs
            .into_iter()
            .chain(all_natives.iter().cloned())
            .collect(),
    );
    if !all_artifacts_ready_batch(&libs_root, &combined_libs) {
        return false;
    }

    if !asset_objects_exist(game_dir, &vanilla_json) {
        return false;
    }

    if !all_natives.is_empty() && !natives_dir(game_dir, minecraft_version).exists() {
        return false;
    }

    true
}

/// Pre-computed runtime download plan so `download_modpack` and `launch` scan
/// manifests and local files once instead of parsing JSONs and statting all
/// ~4,000 assets twice back-to-back.
pub struct RuntimeDownloadPlan {
    game_dir: PathBuf,
    minecraft_version: String,
    loader_version_id: Option<String>,
    vanilla_json: Value,
    loader_json: Option<Value>,
    missing_client: Vec<Artifact>,
    missing_libraries: Vec<Artifact>,
    missing_natives: Vec<Artifact>,
    missing_assets: Vec<Artifact>,
    all_natives: Vec<Artifact>,
    total_libraries_count: usize,
    total_bytes: u64,
}

impl RuntimeDownloadPlan {
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn needs_downloads(&self) -> bool {
        !self.missing_client.is_empty()
            || !self.missing_libraries.is_empty()
            || !self.missing_natives.is_empty()
            || !self.missing_assets.is_empty()
    }

    /// True if any download OR native library extraction is required.
    pub fn needs_work(&self) -> bool {
        self.needs_downloads() || !self.all_natives.is_empty()
    }

    /// True when this plan was built for the exact same game directory,
    /// Minecraft version, and Fabric loader version id.
    pub fn matches(
        &self,
        game_dir: &Path,
        minecraft_version: &str,
        loader_version_id: Option<&str>,
    ) -> bool {
        self.game_dir == game_dir
            && self.minecraft_version == minecraft_version
            && self.loader_version_id.as_deref() == loader_version_id
    }
}

/// True when the local version json, loader profile (when requested), and
/// asset index json already exist on disk, so `plan_launch_dependencies` can
/// run purely offline without issuing network requests.
pub fn local_manifests_ready(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> bool {
    let vanilla_path = version_json_path(game_dir, minecraft_version);
    let Ok(vanilla_json) = read_json_file(&vanilla_path) else {
        return false;
    };
    if let Some(loader_id) = loader_version_id {
        if !loader_profile_valid(&version_json_path(game_dir, loader_id)) {
            return false;
        }
    }
    vanilla_json["assetIndex"]["id"]
        .as_str()
        .is_some_and(|asset_id| {
            game_dir
                .join("assets")
                .join("indexes")
                .join(format!("{asset_id}.json"))
                .is_file()
        })
}

pub async fn plan_launch_dependencies(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> Result<RuntimeDownloadPlan, String> {
    std::fs::create_dir_all(game_dir).map_err(|e| format!("Failed to create game dir: {e}"))?;
    ensure_version_json(game_dir, minecraft_version).await?;
    let vanilla_json = read_json_file(&version_json_path(game_dir, minecraft_version))?;

    let asset_index = &vanilla_json["assetIndex"];
    let asset_id = asset_index["id"]
        .as_str()
        .ok_or_else(|| "Missing Minecraft asset index id".to_string())?
        .to_string();
    let asset_url = asset_index["url"]
        .as_str()
        .ok_or_else(|| "Missing Minecraft asset index URL".to_string())?;
    let index_path = game_dir
        .join("assets")
        .join("indexes")
        .join(format!("{asset_id}.json"));
    if !index_path.exists() {
        download_text_to(asset_url, &index_path).await?;
    }

    let game_dir_owned = game_dir.to_path_buf();
    let mc_owned = minecraft_version.to_string();
    let loader_owned = loader_version_id.map(String::from);

    tokio::task::spawn_blocking(move || {
        let loader_json = match loader_owned.as_deref() {
            Some(id) => {
                let loader_json_path = version_json_path(&game_dir_owned, id);
                if !loader_json_path.exists() {
                    return Err(format!(
                        "Loader version JSON missing: {}",
                        loader_json_path.display()
                    ));
                }
                Some(read_json_file(&loader_json_path)?)
            }
            None => None,
        };

        let client = &vanilla_json["downloads"]["client"];
        let client_url = client["url"]
            .as_str()
            .ok_or_else(|| "Missing Minecraft client download URL".to_string())?;
        let client_artifact = Artifact {
            path: format!("{mc_owned}.jar"),
            url: client_url.to_string(),
            size: client["size"].as_u64().unwrap_or(0),
            sha1: client["sha1"].as_str().map(String::from),
        };
        let version_root = game_dir_owned.join("versions").join(&mc_owned);
        let missing_client: Vec<Artifact> =
            filter_missing_artifacts_batch(&version_root, &[client_artifact])
                .into_iter()
                .map(|(_, a)| a)
                .collect();

        let (mut libraries, mut native_libraries) = collect_library_artifacts(&vanilla_json);
        if let Some(ref loader_json) = loader_json {
            let (mut l_libs, mut l_natives) = collect_library_artifacts(loader_json);
            libraries.append(&mut l_libs);
            native_libraries.append(&mut l_natives);
        }
        libraries = dedupe_artifacts(libraries);
        native_libraries = dedupe_artifacts(native_libraries);
        let total_libraries_count = libraries.len();

        let libs_root = game_dir_owned.join("libraries");
        let missing_libraries: Vec<Artifact> =
            filter_missing_artifacts_batch(&libs_root, &libraries)
                .into_iter()
                .map(|(_, a)| a)
                .collect();
        let missing_natives: Vec<Artifact> =
            filter_missing_artifacts_batch(&libs_root, &native_libraries)
                .into_iter()
                .map(|(_, a)| a)
                .collect();

        let index_json = read_json_file(&index_path)?;
        let asset_root = game_dir_owned.join("assets").join("objects");
        let asset_entries = collect_asset_entries(&index_json);
        let missing_entries = filter_missing_asset_entries_batch(&asset_root, &asset_entries);
        let missing_assets: Vec<Artifact> = if missing_entries.is_empty() {
            Vec::new()
        } else {
            let base_url = asset_base_url();
            missing_entries
                .into_iter()
                .map(|(path, size, hash)| Artifact {
                    url: format!("{base_url}/{path}"),
                    path,
                    size,
                    sha1: Some(hash),
                })
                .collect()
        };

        flush_runtime_caches();

        let total_bytes: u64 = missing_client
            .iter()
            .chain(missing_libraries.iter())
            .chain(missing_natives.iter())
            .chain(missing_assets.iter())
            .map(|a| a.size)
            .sum();

        Ok(RuntimeDownloadPlan {
            game_dir: game_dir_owned,
            minecraft_version: mc_owned,
            loader_version_id: loader_owned,
            vanilla_json,
            loader_json,
            missing_client,
            missing_libraries,
            missing_natives,
            missing_assets,
            all_natives: native_libraries,
            total_libraries_count,
            total_bytes,
        })
    })
    .await
    .map_err(|e| format!("Runtime plan task failed: {e}"))?
}

pub async fn execute_download_plan(
    downloader: &Downloader,
    status: &StatusSink,
    plan: &RuntimeDownloadPlan,
) -> Result<(), String> {
    if !plan.missing_client.is_empty() {
        emit(status, "runtime", "Downloading Minecraft client", true);
    }
    if !plan.missing_libraries.is_empty()
        || !plan.missing_natives.is_empty()
        || !plan.missing_assets.is_empty()
    {
        emit(
            status,
            "runtime",
            &format!(
                "Downloading {} libraries + game assets",
                plan.total_libraries_count
            ),
            true,
        );
    }

    let version_root = plan.game_dir.join("versions").join(&plan.minecraft_version);
    let libs_dir = plan.game_dir.join("libraries");
    let asset_root = plan.game_dir.join("assets").join("objects");
    let dest_natives_dir = natives_dir(&plan.game_dir, &plan.minecraft_version);
    let _ = std::fs::create_dir_all(&dest_natives_dir);

    // Client jar, libraries (+ natives), and assets are completely independent — run concurrently.
    let cas_root = crate::cas::cas_root_for(&plan.game_dir);
    let (client_result, lib_result, asset_result) = tokio::join!(
        async {
            if !plan.missing_client.is_empty() {
                download_missing_artifacts(
                    downloader,
                    &version_root,
                    &cas_root,
                    "minecraft client",
                    &plan.missing_client,
                )
                .await?;
            }
            Ok::<_, String>(())
        },
        async {
            if !plan.missing_libraries.is_empty() {
                download_missing_artifacts(
                    downloader,
                    &libs_dir,
                    &cas_root,
                    "libraries",
                    &plan.missing_libraries,
                )
                .await?;
            }
            if !plan.missing_natives.is_empty() {
                download_missing_artifacts(
                    downloader,
                    &libs_dir,
                    &cas_root,
                    "native libraries",
                    &plan.missing_natives,
                )
                .await?;
            }
            if !plan.all_natives.is_empty() {
                let game_dir = plan.game_dir.clone();
                let mc = plan.minecraft_version.clone();
                let natives = plan.all_natives.clone();
                tokio::task::spawn_blocking(move || {
                    extract_native_libraries(&game_dir, &mc, &natives)
                })
                .await
                .map_err(|e| format!("Native extraction task failed: {e}"))??;
            }
            Ok::<_, String>(())
        },
        async {
            if !plan.missing_assets.is_empty() {
                download_missing_artifacts(
                    downloader,
                    &asset_root,
                    &cas_root,
                    "assets",
                    &plan.missing_assets,
                )
                .await?;
            }
            Ok::<_, String>(())
        },
    );

    client_result?;
    lib_result?;
    asset_result?;

    Ok(())
}

pub async fn ensure_launch_dependencies(
    downloader: &Downloader,
    status: &StatusSink,
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> Result<(), String> {
    emit(status, "runtime", "Fetching version manifest", false);
    let plan = plan_launch_dependencies(game_dir, minecraft_version, loader_version_id).await?;
    execute_download_plan(downloader, status, &plan).await
}

pub async fn prepare_download_plan(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> Result<u64, String> {
    Ok(
        plan_launch_dependencies(game_dir, minecraft_version, loader_version_id)
            .await?
            .total_bytes(),
    )
}

fn emit(status: &StatusSink, phase: &'static str, message: &str, cancelable: bool) {
    status(phase, message, cancelable);
}

pub fn build_launch_args_from_plan(
    plan: &RuntimeDownloadPlan,
    ram_mb: u32,
    identity: &GameIdentity,
    quick_play_server: Option<&str>,
    launcher_version: &str,
) -> Result<Vec<String>, String> {
    build_launch_args_inner(
        &plan.game_dir,
        ram_mb,
        &plan.minecraft_version,
        plan.loader_version_id.as_deref(),
        &plan.vanilla_json,
        plan.loader_json.as_ref(),
        identity,
        quick_play_server,
        launcher_version,
    )
}

pub fn build_launch_args(
    game_dir: &Path,
    ram_mb: u32,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
    identity: &GameIdentity,
    quick_play_server: Option<&str>,
    launcher_version: &str,
) -> Result<Vec<String>, String> {
    let vanilla_json = read_json_file(&version_json_path(game_dir, minecraft_version))?;
    let loader_json = loader_version_id
        .map(|id| read_json_file(&version_json_path(game_dir, id)))
        .transpose()?;
    build_launch_args_inner(
        game_dir,
        ram_mb,
        minecraft_version,
        loader_version_id,
        &vanilla_json,
        loader_json.as_ref(),
        identity,
        quick_play_server,
        launcher_version,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_launch_args_inner(
    game_dir: &Path,
    ram_mb: u32,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
    vanilla_json: &Value,
    loader_json: Option<&Value>,
    identity: &GameIdentity,
    quick_play_server: Option<&str>,
    launcher_version: &str,
) -> Result<Vec<String>, String> {
    let version_name = loader_version_id.unwrap_or(minecraft_version);
    let main_class = loader_json
        .and_then(|json| json["mainClass"].as_str())
        .or_else(|| vanilla_json["mainClass"].as_str())
        .ok_or_else(|| "Missing Minecraft mainClass".to_string())?;

    let classpath = build_classpath(game_dir, minecraft_version, vanilla_json, loader_json);
    let asset_index = vanilla_json["assetIndex"]["id"]
        .as_str()
        .or_else(|| vanilla_json["assets"].as_str())
        .unwrap_or("legacy");

    let vars = launch_vars(
        game_dir,
        minecraft_version,
        version_name,
        asset_index,
        &classpath,
        identity,
        launcher_version,
    );

    // Let the selected JVM tune GC for the actual heap and hardware, as Prism does by default.
    let mut args = vec![
        format!("-Xmx{ram_mb}M"),
        format!("-Xms{}M", ram_mb.min(512)),
    ];

    args.extend(launcher_core::dev::jvm_args()); // empty in a production build

    let mut jvm_args = collect_arguments(vanilla_json, "jvm");
    if let Some(loader_json) = loader_json {
        jvm_args.extend(collect_arguments(loader_json, "jvm"));
    }

    for arg in jvm_args {
        args.push(expand_placeholders(&arg, &vars)?);
    }

    args.push(main_class.to_string());

    let mut game_args = collect_arguments(vanilla_json, "game");
    if let Some(loader_json) = loader_json {
        game_args.extend(collect_arguments(loader_json, "game"));
    }

    for arg in game_args {
        args.push(expand_placeholders(&arg, &vars)?);
    }
    // Vanilla 1.20+ Quick Play: straight into the server, no server list needed.
    if let Some(server) = quick_play_server {
        args.push("--quickPlayMultiplayer".to_string());
        args.push(server.to_string());
    }

    Ok(args)
}

/// Pass `-Dblockfield.drasl=<base>` before the main class when using a non-default
/// Drasl mirror (e.g. `https://skins-ru.blockfield.pro`) so the client mod joins via it.
pub fn inject_drasl_property(args: &mut Vec<String>, skins_base: Option<&str>) {
    let Some(base) = skins_base.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let Ok(validated) = crate::account::drasl_base(Some(base)) else {
        return;
    };
    let clean = validated.trim_end_matches('/');
    if clean == crate::skins::DEFAULT_SERVER {
        return;
    }
    let prop = format!("-Dblockfield.drasl={clean}");
    let insert_at = args.len().min(2);
    args.insert(insert_at, prop);
}

async fn ensure_version_json(game_dir: &Path, minecraft_version: &str) -> Result<(), String> {
    let path = version_json_path(game_dir, minecraft_version);
    if path.exists() {
        return Ok(());
    }

    let manifest = fetch_json(&version_manifest_url()).await?;
    let url = manifest["versions"]
        .as_array()
        .and_then(|versions| {
            versions.iter().find_map(|version| {
                (version["id"].as_str() == Some(minecraft_version))
                    .then(|| version["url"].as_str())
                    .flatten()
            })
        })
        .ok_or_else(|| format!("Minecraft version not found: {minecraft_version}"))?;

    download_text_to(url, &path).await
}

async fn fetch_json(url: &str) -> Result<Value, String> {
    let bytes = fetch_bytes(url).await?;
    serde_json::from_slice(&bytes).map_err(|e| format!("Failed to parse JSON from {url}: {e}"))
}

/// Fetch metadata pinned by a manifest SHA-1: the bytes must match the pin
/// *before* they replace the local file, so a stale CDN object that still
/// parses never becomes trusted metadata and the previous file survives.
async fn download_pinned_text_to(url: &str, path: &Path, sha1: &str) -> Result<(), String> {
    let bytes = fetch_bytes(url).await?;
    {
        use sha1::Digest;
        let actual = crate::download::hex_digest(&sha1::Sha1::digest(&bytes));
        if !actual.eq_ignore_ascii_case(sha1) {
            return Err(format!(
                "Metadata from {url} does not match its pinned SHA-1"
            ));
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    let partial = crate::download::partial_path(path);
    std::fs::write(&partial, &bytes)
        .map_err(|e| format!("Failed to write {}: {e}", partial.display()))?;
    crate::download::activate_partial(&partial, path)
        .map_err(|e| format!("Failed to activate {}: {e}", path.display()))
}

async fn download_text_to(url: &str, path: &Path) -> Result<(), String> {
    let bytes = fetch_bytes(url).await?;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }

    let partial = crate::download::partial_path(path);
    std::fs::write(&partial, bytes)
        .map_err(|e| format!("Failed to write {}: {e}", partial.display()))?;
    crate::download::activate_partial(&partial, path)
        .map_err(|e| format!("Failed to activate {}: {e}", path.display()))
}

/// Re-download the version json and asset index when their bytes no longer
/// match the manifest pins, so per-file hash checks trust fresh metadata.
/// A corrupt manifest file heals here instead of aborting the verify.
pub async fn heal_runtime_manifests(
    game_dir: &Path,
    minecraft_version: &str,
) -> Result<(), String> {
    let manifest = fetch_json(&version_manifest_url()).await?;
    let entry = manifest["versions"]
        .as_array()
        .and_then(|versions| {
            versions
                .iter()
                .find(|version| version["id"].as_str() == Some(minecraft_version))
        })
        .ok_or_else(|| format!("Minecraft version not found: {minecraft_version}"))?;
    let url = entry["url"]
        .as_str()
        .ok_or_else(|| format!("Minecraft version has no URL: {minecraft_version}"))?;
    let path = version_json_path(game_dir, minecraft_version);
    if let Some(expected) = entry["sha1"].as_str() {
        if !file_matches_sha1(&path, expected) {
            download_pinned_text_to(url, &path, expected).await?;
        }
    } else if !path.is_file() {
        download_text_to(url, &path).await?;
    }
    let vanilla = read_json_file(&path)?;
    let asset_index = &vanilla["assetIndex"];
    if let (Some(id), Some(url), Some(sha1)) = (
        asset_index["id"].as_str(),
        asset_index["url"].as_str(),
        asset_index["sha1"].as_str(),
    ) {
        let index_path = game_dir
            .join("assets")
            .join("indexes")
            .join(format!("{id}.json"));
        if !file_matches_sha1(&index_path, sha1) {
            download_pinned_text_to(url, &index_path, sha1).await?;
        }
    }
    Ok(())
}

/// Final delete-time gate: `path` must stay under `game_dir` with no
/// symlinked ancestor below it. A symlink at `path` itself is allowed —
/// `remove_file` on a link deletes only the link, never its target.
fn confined_under(game_dir: &Path, path: &Path) -> bool {
    if !path.starts_with(game_dir) {
        return false;
    }
    let mut current = path;
    while let Some(parent) = current.parent() {
        if parent == game_dir || !parent.starts_with(game_dir) {
            break;
        }
        if std::fs::symlink_metadata(parent).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return false;
        }
        current = parent;
    }
    true
}

/// One corrupt runtime file delete, confined to `game_dir`: a symlink at
/// `path` deletes only the link, never its target. `NotFound` (a racing
/// re-download already healed it) still counts as healed; any other delete
/// error fails closed so an unhealed file never reports `Ok`.
fn remove_corrupt_file(game_dir: &Path, path: &Path) -> Result<PathBuf, String> {
    if !confined_under(game_dir, path) {
        return Err(format!(
            "Не удалось удалить {}: вне игровой папки",
            path.display()
        ));
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(path.to_path_buf()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(error) => Err(format!("Не удалось удалить {}: {error}", path.display())),
    }
}

/// Blocking hash scan plus deletion, designed for `spawn_blocking`: removes
/// every same-size-corrupt runtime file and returns what was removed.
/// Re-checks confinement at delete time, so a path built without
/// `confined_path` (or a symlink planted after the scan) can never pull a
/// delete outside `game_dir`: an unhealed file returns `Err`, never `Ok`.
pub fn heal_corrupt_runtime_files(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    let corrupt =
        find_corrupt_runtime_files_with_hashes(game_dir, minecraft_version, loader_version_id)?;
    let cas_root = crate::cas::cas_root_for(game_dir);
    let mut removed = Vec::new();
    for (path, expected_sha1) in &corrupt {
        // Check and evict the corresponding SHA-1 CAS object ONLY if the CAS copy itself
        // is corrupt; retain healthy CAS objects when only the installed copy was damaged.
        if let Some(sha1) = expected_sha1.as_deref() {
            let _ = crate::cas::verify_or_evict_sha1(&cas_root, sha1);
        }
        removed.push(remove_corrupt_file(game_dir, path)?);
    }
    Ok(removed)
}
/// Version metadata, loader profiles and the asset index are each fetched with
/// a single attempt elsewhere; bulk file downloads retry 3x. One lost packet
/// must not fail the whole update, so metadata gets the same 3 attempts.
async fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut last_error = String::new();
    for attempt in 1..=3 {
        match fetch_bytes_once(url).await {
            Ok(bytes) => return Ok(bytes),
            Err(error) => {
                last_error = error;
                if attempt < 3 {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                }
            }
        }
    }
    Err(format!("{last_error} (after 3 attempts)"))
}

async fn fetch_bytes_once(url: &str) -> Result<Vec<u8>, String> {
    let bytes = metadata_client()?
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Failed to fetch {url}: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("Failed to read {url}: {e}"))?;
    Ok(bytes.to_vec())
}

fn metadata_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    Ok(CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .tcp_nodelay(true)
            .build()
            .expect("valid metadata HTTP client")
    }))
}

async fn download_missing_artifacts(
    downloader: &Downloader,
    root: &Path,
    cas_root: &Path,
    label: &str,
    missing: &[Artifact],
) -> Result<(), String> {
    if missing.is_empty() {
        return Ok(());
    }

    let total_bytes: u64 = missing.iter().map(|a| a.size).sum();
    let file_count = missing.len();
    let root = root.to_path_buf();
    let cas_root = cas_root.to_path_buf();
    let label = label.to_string();
    let track_sha256 = crate::installed_files::is_active();

    // Validate confinement and pre-create each unique parent directory once.
    let mut prepared: Vec<(usize, Artifact, PathBuf)> = Vec::with_capacity(missing.len());
    let mut created_dirs: HashSet<PathBuf> = HashSet::new();
    let mut safe_dirs: HashMap<String, bool> = HashMap::new();
    for (index, artifact) in missing.iter().enumerate() {
        let Some(dest) = confined_path_cached(&root, &artifact.path, &mut safe_dirs) else {
            return Err(format!(
                "Refused unsafe download path: {}/{}",
                label, artifact.path
            ));
        };
        if let Some(parent) = dest.parent() {
            if created_dirs.insert(parent.to_path_buf()) {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
            }
        }
        prepared.push((index, artifact.clone(), dest));
    }

    // Mostly tiny asset objects from Mojang's CDN; global semaphore in Downloader bounds sockets.
    const PARALLEL: usize = 32;

    let results: Vec<Result<Option<(String, RuntimeVerifiedEntry)>, String>> =
        futures_util::stream::iter(prepared)
            .map(|(index, artifact, dest)| {
                let label = label.clone();
                let cas_root = cas_root.clone();
                async move {
                    let file_label = format!("{}/{}", label, artifact.path);
                    // Try shared SHA-1 CAS first (instant hardlink when switching Game <-> Workshop),
                    // verifying the cached object's SHA-1 before promoting it into the profile.
                    if let Some(expected_sha1) = artifact.sha1.as_deref() {
                        if crate::cas::has_sha1_object(&cas_root, expected_sha1, artifact.size)
                            && crate::cas::verify_or_evict_sha1(&cas_root, expected_sha1)
                        {
                            let materialized = crate::cas::materialize_sha1_immutable(
                                &cas_root,
                                expected_sha1,
                                &dest,
                                None,
                            );
                            if matches!(materialized, Ok(true)) {
                                if artifact.size > 0 {
                                    downloader.record_progress_bytes(
                                        artifact.size,
                                        &file_label,
                                        index + 1,
                                        file_count,
                                        artifact.size,
                                        artifact.size,
                                    );
                                }
                                let marker = file_identity(&dest).map(|(mtime_ns, size)| {
                                    (
                                        artifact.path.clone(),
                                        RuntimeVerifiedEntry {
                                            mtime_ns,
                                            size,
                                            sha1: expected_sha1.to_string(),
                                            ok: true,
                                        },
                                    )
                                });
                                return Ok(marker);
                            }
                        }
                    }

                    let mut downloaded: u64 = 0;
                    let partial = crate::download::partial_path(&dest);
                    let digests = downloader
                        .download_partial_with_hashes(
                            &artifact.url,
                            &partial,
                            &file_label,
                            artifact.size,
                            index + 1,
                            file_count,
                            &mut downloaded,
                            total_bytes,
                            artifact.sha1.is_some(),
                            track_sha256,
                        )
                        .await
                        .map_err(|e| format!("Failed to download {}: {}", file_label, e))?;

                    if artifact.size > 0 {
                        let actual_size = partial
                            .metadata()
                            .map_err(|e| format!("Failed to stat {}: {}", partial.display(), e))?
                            .len();
                        if actual_size != artifact.size {
                            let _ = std::fs::remove_file(&partial);
                            return Err(format!(
                                "Size mismatch for {}: expected {}, got {}",
                                file_label, artifact.size, actual_size
                            ));
                        }
                    }
                    verify_downloaded_digest(
                        &partial,
                        &artifact,
                        digests.sha1.as_deref(),
                        &file_label,
                    )?;
                    // Activate verified download directly into profile first so a CAS I/O hiccup
                    // can never fail an already-verified download, then populate CAS best-effort.
                    crate::download::activate_partial_with_sha256(
                        &partial,
                        &dest,
                        digests.sha256.as_deref(),
                    )
                    .map_err(|e| format!("Failed to activate {}: {}", dest.display(), e))?;
                    if let Some(expected_sha1) = artifact.sha1.as_deref() {
                        let _ = crate::cas::ingest_sha1_existing(&cas_root, &dest, expected_sha1);
                    }
                    let marker = artifact.sha1.as_deref().and_then(|expected| {
                        file_identity(&dest).map(|(mtime_ns, size)| {
                            (
                                artifact.path.clone(),
                                RuntimeVerifiedEntry {
                                    mtime_ns,
                                    size,
                                    sha1: expected.to_string(),
                                    ok: true,
                                },
                            )
                        })
                    });
                    Ok(marker)
                }
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;

    let mut staged = Vec::new();
    let mut first_err: Option<String> = None;
    for res in results {
        match res {
            Ok(Some(entry)) => staged.push(entry),
            Ok(None) => {}
            Err(e) if first_err.is_none() => first_err = Some(e),
            Err(_) => {}
        }
    }
    if !staged.is_empty() {
        store_runtime_entries(&root, staged);
    }
    // One write per root for every marker staged above, even when some files failed.
    flush_runtime_caches();

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

fn metadata_identity(metadata: &std::fs::Metadata) -> Option<(u128, u64)> {
    if !metadata.is_file() {
        return None;
    }
    let mtime_ns = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime_ns, metadata.len()))
}

fn artifact_needs_download(root: &Path, artifact: &Artifact) -> bool {
    let path = root.join(&artifact.path);
    let Ok(metadata) = path.metadata() else {
        return true;
    };
    if !metadata.is_file() {
        return true;
    }
    if artifact.size > 0 && metadata.len() != artifact.size {
        return true;
    }
    let Some(expected) = artifact.sha1.as_deref() else {
        return false;
    };
    let Some((mtime_ns, size)) = metadata_identity(&metadata) else {
        return true;
    };
    !runtime_file_verified_with_stat(root, &artifact.path, &path, mtime_ns, size, expected)
}

/// Snapshot the verified cache for `root` once (O(1) Arc clone, refreshing from
/// disk at most once per batch instead of once per file).
fn snapshot_runtime_dir(root: &Path) -> Arc<HashMap<String, RuntimeVerifiedEntry>> {
    let mut guard = RUNTIME_VERIFIED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = guard
        .entry(root.to_path_buf())
        .or_insert_with(|| load_cached_dir(root));
    if !dir.dirty {
        let cache_path = runtime_cache_path(root);
        match file_identity(&cache_path) {
            Some(stamp) if stamp != dir.file_stamp => {
                dir.files = Arc::new(read_runtime_cache(&cache_path).files);
                dir.file_stamp = stamp;
            }
            None if dir.file_stamp != (0, 0) => {
                dir.files = Arc::new(HashMap::new());
                dir.file_stamp = (0, 0);
            }
            _ => {}
        }
    }
    Arc::clone(&dir.files)
}

fn store_runtime_entries(root: &Path, entries: Vec<(String, RuntimeVerifiedEntry)>) {
    if entries.is_empty() {
        return;
    }
    let mut guard = RUNTIME_VERIFIED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = guard
        .entry(root.to_path_buf())
        .or_insert_with(|| load_cached_dir(root));
    let map = Arc::make_mut(&mut dir.files);
    for (rel, entry) in entries {
        map.insert(rel, entry);
    }
    dir.dirty = true;
}

fn filter_missing_asset_entries_batch(
    root: &Path,
    entries: &[(String, u64, String)],
) -> Vec<(String, u64, String)> {
    if entries.is_empty() {
        return Vec::new();
    }
    let cached = snapshot_runtime_dir(root);
    let mut missing_indices: Vec<usize> = Vec::new();
    let mut to_hash: Vec<(usize, PathBuf, u128, u64)> = Vec::new();

    for (idx, (rel, expected_size, expected_sha1)) in entries.iter().enumerate() {
        let path = root.join(rel);
        let Ok(metadata) = path.metadata() else {
            missing_indices.push(idx);
            continue;
        };
        if !metadata.is_file() || (*expected_size > 0 && metadata.len() != *expected_size) {
            missing_indices.push(idx);
            continue;
        }
        let Some((mtime_ns, size)) = metadata_identity(&metadata) else {
            missing_indices.push(idx);
            continue;
        };
        if let Some(entry) = cached.get(rel.as_str()) {
            if entry.mtime_ns == mtime_ns
                && entry.size == size
                && entry.sha1.eq_ignore_ascii_case(expected_sha1)
            {
                if !entry.ok {
                    missing_indices.push(idx);
                }
                continue;
            }
        }
        to_hash.push((idx, path, mtime_ns, size));
    }

    if !to_hash.is_empty() {
        let workers = parallel_workers(to_hash.len());
        let cursor = AtomicUsize::new(0);
        let hashed: Vec<(usize, bool, u128, u64)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let entries_ref = entries;
                let to_hash_ref = &to_hash;
                let cursor_ref = &cursor;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let pos = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some((idx, path, mtime_ns, size)) = to_hash_ref.get(pos) else {
                            break;
                        };
                        let ok = file_matches_sha1(path, &entries_ref[*idx].2);
                        local.push((*idx, ok, *mtime_ns, *size));
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(to_hash.len());
            for h in handles {
                if let Ok(mut chunk) = h.join() {
                    all.append(&mut chunk);
                }
            }
            all
        });

        let mut new_entries = Vec::with_capacity(hashed.len());
        for (idx, ok, mtime_ns, size) in hashed {
            let (rel, _, expected_sha1) = &entries[idx];
            new_entries.push((
                rel.clone(),
                RuntimeVerifiedEntry {
                    mtime_ns,
                    size,
                    sha1: expected_sha1.clone(),
                    ok,
                },
            ));
            if !ok {
                missing_indices.push(idx);
            }
        }
        store_runtime_entries(root, new_entries);
    }

    missing_indices.sort_unstable();
    missing_indices
        .into_iter()
        .map(|i| entries[i].clone())
        .collect()
}

fn all_asset_entries_ready_batch(root: &Path, entries: &[(String, u64, String)]) -> bool {
    if entries.is_empty() {
        return true;
    }
    let cached = snapshot_runtime_dir(root);
    let mut to_hash: Vec<(usize, PathBuf, u128, u64)> = Vec::new();

    for (idx, (rel, expected_size, expected_sha1)) in entries.iter().enumerate() {
        let path = root.join(rel);
        let Ok(metadata) = path.metadata() else {
            return false;
        };
        if !metadata.is_file() || (*expected_size > 0 && metadata.len() != *expected_size) {
            return false;
        }
        let Some((mtime_ns, size)) = metadata_identity(&metadata) else {
            return false;
        };
        if let Some(entry) = cached.get(rel.as_str()) {
            if entry.mtime_ns == mtime_ns
                && entry.size == size
                && entry.sha1.eq_ignore_ascii_case(expected_sha1)
            {
                if !entry.ok {
                    return false;
                }
                continue;
            }
        }
        to_hash.push((idx, path, mtime_ns, size));
    }

    if to_hash.is_empty() {
        return true;
    }

    let workers = parallel_workers(to_hash.len());
    let cursor = AtomicUsize::new(0);
    let hashed: Vec<(usize, bool, u128, u64)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let entries_ref = entries;
            let to_hash_ref = &to_hash;
            let cursor_ref = &cursor;
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let pos = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    let Some((idx, path, mtime_ns, size)) = to_hash_ref.get(pos) else {
                        break;
                    };
                    let ok = file_matches_sha1(path, &entries_ref[*idx].2);
                    local.push((*idx, ok, *mtime_ns, *size));
                }
                local
            }));
        }
        let mut all = Vec::with_capacity(to_hash.len());
        for h in handles {
            if let Ok(mut chunk) = h.join() {
                all.append(&mut chunk);
            }
        }
        all
    });

    let mut all_ok = true;
    let mut new_entries = Vec::with_capacity(hashed.len());
    for (idx, ok, mtime_ns, size) in hashed {
        let (rel, _, expected_sha1) = &entries[idx];
        new_entries.push((
            rel.clone(),
            RuntimeVerifiedEntry {
                mtime_ns,
                size,
                sha1: expected_sha1.clone(),
                ok,
            },
        ));
        if !ok {
            all_ok = false;
        }
    }
    store_runtime_entries(root, new_entries);
    all_ok
}

fn filter_missing_artifacts_batch(root: &Path, artifacts: &[Artifact]) -> Vec<(usize, Artifact)> {
    if artifacts.is_empty() {
        return Vec::new();
    }
    let cached = snapshot_runtime_dir(root);
    let mut missing_indices: Vec<usize> = Vec::new();
    let mut to_hash: Vec<(usize, PathBuf, u128, u64)> = Vec::new();

    for (idx, artifact) in artifacts.iter().enumerate() {
        let path = root.join(&artifact.path);
        let Ok(metadata) = path.metadata() else {
            missing_indices.push(idx);
            continue;
        };
        if !metadata.is_file() || (artifact.size > 0 && metadata.len() != artifact.size) {
            missing_indices.push(idx);
            continue;
        }
        let Some(expected) = artifact.sha1.as_deref() else {
            continue;
        };
        let Some((mtime_ns, size)) = metadata_identity(&metadata) else {
            missing_indices.push(idx);
            continue;
        };
        if let Some(entry) = cached.get(&artifact.path) {
            if entry.mtime_ns == mtime_ns
                && entry.size == size
                && entry.sha1.eq_ignore_ascii_case(expected)
            {
                if !entry.ok {
                    missing_indices.push(idx);
                }
                continue;
            }
        }
        to_hash.push((idx, path, mtime_ns, size));
    }

    if !to_hash.is_empty() {
        let workers = parallel_workers(to_hash.len());
        let cursor = AtomicUsize::new(0);
        let hashed: Vec<(usize, bool, u128, u64)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let artifacts_ref = artifacts;
                let to_hash_ref = &to_hash;
                let cursor_ref = &cursor;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let pos = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some((idx, path, mtime_ns, size)) = to_hash_ref.get(pos) else {
                            break;
                        };
                        let expected = artifacts_ref[*idx].sha1.as_deref().unwrap_or_default();
                        let ok = file_matches_sha1(path, expected);
                        local.push((*idx, ok, *mtime_ns, *size));
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(to_hash.len());
            for h in handles {
                if let Ok(mut chunk) = h.join() {
                    all.append(&mut chunk);
                }
            }
            all
        });

        let mut new_entries = Vec::with_capacity(hashed.len());
        for (idx, ok, mtime_ns, size) in hashed {
            let artifact = &artifacts[idx];
            if let Some(expected) = artifact.sha1.as_deref() {
                new_entries.push((
                    artifact.path.clone(),
                    RuntimeVerifiedEntry {
                        mtime_ns,
                        size,
                        sha1: expected.to_string(),
                        ok,
                    },
                ));
            }
            if !ok {
                missing_indices.push(idx);
            }
        }
        store_runtime_entries(root, new_entries);
    }

    missing_indices.sort_unstable();
    missing_indices
        .into_iter()
        .map(|i| (i, artifacts[i].clone()))
        .collect()
}

fn all_artifacts_ready_batch(root: &Path, artifacts: &[Artifact]) -> bool {
    if artifacts.is_empty() {
        return true;
    }
    let cached = snapshot_runtime_dir(root);
    let mut to_hash: Vec<(usize, PathBuf, u128, u64)> = Vec::new();

    for (idx, artifact) in artifacts.iter().enumerate() {
        let path = root.join(&artifact.path);
        let Ok(metadata) = path.metadata() else {
            return false;
        };
        if !metadata.is_file() || (artifact.size > 0 && metadata.len() != artifact.size) {
            return false;
        }
        let Some(expected) = artifact.sha1.as_deref() else {
            continue;
        };
        let Some((mtime_ns, size)) = metadata_identity(&metadata) else {
            return false;
        };
        if let Some(entry) = cached.get(&artifact.path) {
            if entry.mtime_ns == mtime_ns
                && entry.size == size
                && entry.sha1.eq_ignore_ascii_case(expected)
            {
                if !entry.ok {
                    return false;
                }
                continue;
            }
        }
        to_hash.push((idx, path, mtime_ns, size));
    }

    if to_hash.is_empty() {
        return true;
    }

    let workers = parallel_workers(to_hash.len());
    let cursor = AtomicUsize::new(0);
    let hashed: Vec<(usize, bool, u128, u64)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let artifacts_ref = artifacts;
            let to_hash_ref = &to_hash;
            let cursor_ref = &cursor;
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let pos = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    let Some((idx, path, mtime_ns, size)) = to_hash_ref.get(pos) else {
                        break;
                    };
                    let expected = artifacts_ref[*idx].sha1.as_deref().unwrap_or_default();
                    let ok = file_matches_sha1(path, expected);
                    local.push((*idx, ok, *mtime_ns, *size));
                }
                local
            }));
        }
        let mut all = Vec::with_capacity(to_hash.len());
        for h in handles {
            if let Ok(mut chunk) = h.join() {
                all.append(&mut chunk);
            }
        }
        all
    });

    let mut all_ok = true;
    let mut new_entries = Vec::with_capacity(hashed.len());
    for (idx, ok, mtime_ns, size) in hashed {
        let artifact = &artifacts[idx];
        if let Some(expected) = artifact.sha1.as_deref() {
            new_entries.push((
                artifact.path.clone(),
                RuntimeVerifiedEntry {
                    mtime_ns,
                    size,
                    sha1: expected.to_string(),
                    ok,
                },
            ));
        }
        if !ok {
            all_ok = false;
        }
    }
    store_runtime_entries(root, new_entries);
    all_ok
}

/// Verified-marker cache for runtime artifacts (#67).
///
/// Hashing every asset on each readiness probe would stall startup and the
/// 60-second background re-check. Files verified against the metadata hashes
/// (on download, or by an explicit verify) record (mtime, size, sha1) in a
/// small JSON next to them; the probe re-hashes only when the stats or the
/// expected hash changed. A same-size corruption flips mtime in practice, so
/// it is caught on the next probe; an mtime-preserving swap is caught on the
/// next explicit verify. Cache roots (libraries/, assets/objects/,
/// versions/<mc>/) are launcher-managed, never pack-managed, so the packwiz
/// installer cannot prune them.
const RUNTIME_VERIFIED_FILE: &str = ".blockfield-verified.json";

#[derive(Default, Serialize, Deserialize)]
struct RuntimeVerifiedCache {
    files: HashMap<String, RuntimeVerifiedEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RuntimeVerifiedEntry {
    mtime_ns: u128,
    size: u64,
    sha1: String,
    ok: bool,
}

// ponytail: one in-memory copy per cache root; a global app-data cache
// would need threading through every probe. Stores only mark the copy dirty;
// flush_runtime_caches persists once per probe/download pass, so a pass over
// thousands of assets is one small write per root, not quadratic I/O.
static RUNTIME_VERIFIED: LazyLock<Mutex<HashMap<PathBuf, CachedDir>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct CachedDir {
    file_stamp: (u128, u64),
    files: Arc<HashMap<String, RuntimeVerifiedEntry>>,
    dirty: bool,
}

fn load_cached_dir(root: &Path) -> CachedDir {
    let cache_path = runtime_cache_path(root);
    // A torn or foreign file reads as empty, never as an error: the pass
    // simply re-hashes and overwrites it on flush.
    let (file_stamp, cache) = match file_identity(&cache_path) {
        Some(stamp) => (stamp, read_runtime_cache(&cache_path)),
        None => ((0, 0), RuntimeVerifiedCache::default()),
    };
    CachedDir {
        file_stamp,
        files: Arc::new(cache.files),
        dirty: false,
    }
}

fn runtime_cache_path(root: &Path) -> PathBuf {
    root.join(RUNTIME_VERIFIED_FILE)
}

fn file_identity(path: &Path) -> Option<(u128, u64)> {
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mtime_ns = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime_ns, metadata.len()))
}

fn read_runtime_cache(path: &Path) -> RuntimeVerifiedCache {
    std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

fn cached_runtime_entry(root: &Path, rel: &str) -> Option<RuntimeVerifiedEntry> {
    let mut guard = RUNTIME_VERIFIED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = guard
        .entry(root.to_path_buf())
        .or_insert_with(|| load_cached_dir(root));
    // A clean copy tracks the file: reload when something else rewrote it. A
    // dirty copy is newer than the file by definition, so it wins.
    if !dir.dirty {
        let cache_path = runtime_cache_path(root);
        match file_identity(&cache_path) {
            Some(stamp) if stamp != dir.file_stamp => {
                dir.files = Arc::new(read_runtime_cache(&cache_path).files);
                dir.file_stamp = stamp;
            }
            None if dir.file_stamp != (0, 0) => {
                dir.files = Arc::new(HashMap::new());
                dir.file_stamp = (0, 0);
            }
            _ => {}
        }
    }
    dir.files.get(rel).cloned()
}

fn store_runtime_entry(root: &Path, rel: &str, entry: RuntimeVerifiedEntry) {
    let mut guard = RUNTIME_VERIFIED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = guard
        .entry(root.to_path_buf())
        .or_insert_with(|| load_cached_dir(root));
    Arc::make_mut(&mut dir.files).insert(rel.to_string(), entry);
    dir.dirty = true;
}

/// Persist every staged marker once. Atomic temp-file + rename (the same
/// helper downloads use): a crash keeps the previous complete copy, never a
/// torn one. Best-effort — a failed write just means re-hashing next pass.
fn flush_runtime_caches() {
    let mut guard = RUNTIME_VERIFIED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for (root, dir) in guard.iter_mut() {
        if !dir.dirty {
            continue;
        }
        if write_runtime_cache(root, &dir.files) {
            dir.file_stamp = file_identity(&runtime_cache_path(root)).unwrap_or((0, 0));
            dir.dirty = false;
        }
    }
}

fn write_runtime_cache(root: &Path, files: &HashMap<String, RuntimeVerifiedEntry>) -> bool {
    #[derive(Serialize)]
    struct RuntimeVerifiedCacheRef<'a> {
        files: &'a HashMap<String, RuntimeVerifiedEntry>,
    }
    let Ok(bytes) = serde_json::to_vec(&RuntimeVerifiedCacheRef { files }) else {
        return false;
    };
    if std::fs::create_dir_all(root).is_err() {
        return false;
    }
    let path = runtime_cache_path(root);
    let partial = crate::download::partial_path(&path);
    if std::fs::write(&partial, bytes).is_err() {
        return false;
    }
    crate::download::activate_partial(&partial, &path).is_ok()
}

/// Size already matched: a cached verified marker keeps the probe to a stat
/// call, otherwise the bytes are hashed against the metadata sha1 now and the
/// marker is stored, so the next probe is cheap again.
#[cfg(test)]
fn runtime_file_verified(root: &Path, artifact: &Artifact) -> bool {
    let Some(expected) = artifact.sha1.as_deref() else {
        return true;
    };
    let path = root.join(&artifact.path);
    let Some((mtime_ns, size)) = file_identity(&path) else {
        return false;
    };
    runtime_file_verified_with_stat(root, &artifact.path, &path, mtime_ns, size, expected)
}

fn runtime_file_verified_with_stat(
    root: &Path,
    rel: &str,
    path: &Path,
    mtime_ns: u128,
    size: u64,
    expected: &str,
) -> bool {
    if let Some(entry) = cached_runtime_entry(root, rel) {
        if entry.mtime_ns == mtime_ns
            && entry.size == size
            && entry.sha1.eq_ignore_ascii_case(expected)
        {
            return entry.ok;
        }
    }
    let ok = file_matches_sha1(path, expected);
    store_runtime_entry(
        root,
        rel,
        RuntimeVerifiedEntry {
            mtime_ns,
            size,
            sha1: expected.to_string(),
            ok,
        },
    );
    ok
}

/// Size already matched: reject same-size corruption against the metadata hash.
/// Uses the inline streaming SHA-1 when available; falls back to hashing the
/// file on disk when resumed. Artifacts without a hash keep the size check.
fn verify_downloaded_digest(
    partial: &Path,
    artifact: &Artifact,
    precomputed_sha1: Option<&str>,
    label: &str,
) -> Result<(), String> {
    let Some(expected) = artifact.sha1.as_deref() else {
        return Ok(());
    };
    let matches = match precomputed_sha1 {
        Some(actual) => actual.eq_ignore_ascii_case(expected),
        None => crate::download::Downloader::sha1_file(partial)
            .is_ok_and(|actual| actual.eq_ignore_ascii_case(expected)),
    };
    if matches {
        Ok(())
    } else {
        let _ = std::fs::remove_file(partial);
        Err(format!("SHA-1 mismatch for {label}: content changed"))
    }
}

#[cfg(test)]
fn verify_downloaded_hash(partial: &Path, artifact: &Artifact, label: &str) -> Result<(), String> {
    verify_downloaded_digest(partial, artifact, None, label)
}

fn file_matches_sha1(path: &Path, sha1: &str) -> bool {
    crate::download::Downloader::sha1_file(path)
        .is_ok_and(|actual| actual.eq_ignore_ascii_case(sha1))
}

/// A manifest-derived relative path confined to `root` for write/delete:
/// rejects unsafe relatives, then refuses any existing symlinked ancestor
/// below `root` — a linked dir would resolve outside `root` and a write or
/// delete through it would escape. The target itself is judged by the caller:
/// a symlink there is never verified content (delete the link, never follow
/// it). Mirrors `installed_files::safe_file` without requiring the target to
/// exist, so fresh downloads (no file yet) can use it too.
#[cfg(all(test, unix))]
fn confined_path(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut cache = HashMap::new();
    confined_path_cached(root, relative, &mut cache)
}

fn confined_path_cached(
    root: &Path,
    relative: &str,
    safe_dirs: &mut HashMap<String, bool>,
) -> Option<PathBuf> {
    if !crate::installed_files::valid_relative(relative) {
        return None;
    }
    let joined = root.join(relative);
    if !joined.starts_with(root) {
        return None;
    }
    if let Some((parent, _)) = relative.rsplit_once('/') {
        if let Some(&ok) = safe_dirs.get(parent) {
            if !ok {
                return None;
            }
            return Some(joined);
        }
        let mut current = root.to_path_buf();
        let mut prefix = String::new();
        for part in parent.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            current.push(part);
            if let Some(&ok) = safe_dirs.get(&prefix) {
                if !ok {
                    return None;
                }
                continue;
            }
            let ok = !std::fs::symlink_metadata(&current)
                .is_ok_and(|meta| meta.file_type().is_symlink());
            safe_dirs.insert(prefix.clone(), ok);
            if !ok {
                return None;
            }
        }
    }
    Some(joined)
}

/// Every runtime file the local metadata pins with a hash, reported when it
/// exists but its bytes no longer match (size-only checks call it healthy).
/// Missing files are not listed: the downloader already fetches those.
pub fn find_corrupt_runtime_files(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    find_corrupt_runtime_files_with_hashes(game_dir, minecraft_version, loader_version_id)
        .map(|items| items.into_iter().map(|(path, _)| path).collect())
}

fn find_corrupt_runtime_files_with_hashes(
    game_dir: &Path,
    minecraft_version: &str,
    loader_version_id: Option<&str>,
) -> Result<Vec<(PathBuf, Option<String>)>, String> {
    let mut corrupt: Vec<(PathBuf, Option<String>)> = Vec::new();
    let vanilla_json = read_json_file(&version_json_path(game_dir, minecraft_version))?;

    struct VerifyTask {
        root_kind: u8, // 0 = version, 1 = libs, 2 = assets
        rel: String,
        path: PathBuf,
        expected_sha1: String,
        mtime_ns: u128,
        size: u64,
    }
    let mut tasks: Vec<VerifyTask> = Vec::new();
    let version_root = game_dir.join("versions").join(minecraft_version);
    let libs_root = game_dir.join("libraries");
    let objects_root = game_dir.join("assets").join("objects");

    let client = &vanilla_json["downloads"]["client"];
    if let Some(expected) = client["sha1"].as_str() {
        let expected_size = client["size"].as_u64().unwrap_or(0);
        // Fixed-format but still manifest-adjacent: route through the same
        // confinement, so a symlinked versions/ dir cannot pull the client
        // jar outside game_dir into the delete set.
        let relative = format!("versions/{minecraft_version}/{minecraft_version}.jar");
        let mut root_dirs = HashMap::new();
        if let Some(jar) = confined_path_cached(game_dir, &relative, &mut root_dirs) {
            if let Ok(meta) = std::fs::metadata(&jar) {
                if meta.is_file() {
                    if expected_size > 0 && meta.len() != expected_size {
                        corrupt.push((jar, Some(expected.to_string())));
                    } else if let Some((mtime_ns, size)) = metadata_identity(&meta) {
                        tasks.push(VerifyTask {
                            root_kind: 0,
                            rel: format!("{minecraft_version}.jar"),
                            path: jar,
                            expected_sha1: expected.to_string(),
                            mtime_ns,
                            size,
                        });
                    }
                }
            }
        }
    }

    let mut jsons = vec![vanilla_json.clone()];
    if let Some(loader_version_id) = loader_version_id {
        jsons.push(read_json_file(&version_json_path(
            game_dir,
            loader_version_id,
        ))?);
    }
    let mut lib_safe_dirs = HashMap::new();
    let mut seen_libs = HashSet::new();
    for json in &jsons {
        let (libraries, natives) = collect_library_artifacts(json);
        for artifact in libraries.into_iter().chain(natives) {
            let Some(expected) = artifact.sha1 else {
                continue;
            };
            if !seen_libs.insert(artifact.path.clone()) {
                continue;
            }
            let Some(path) = confined_path_cached(&libs_root, &artifact.path, &mut lib_safe_dirs)
            else {
                continue;
            };
            let Ok(lmeta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            // A symlink is never verified content: remove the link itself,
            // never follow it.
            if lmeta.file_type().is_symlink() {
                corrupt.push((path, None));
                continue;
            }
            if !lmeta.is_file() {
                continue;
            }
            if artifact.size > 0 && lmeta.len() != artifact.size {
                corrupt.push((path, Some(expected)));
                continue;
            }
            if let Some((mtime_ns, size)) = metadata_identity(&lmeta) {
                tasks.push(VerifyTask {
                    root_kind: 1,
                    rel: artifact.path,
                    path,
                    expected_sha1: expected,
                    mtime_ns,
                    size,
                });
            }
        }
    }

    if let Some(asset_id) = vanilla_json["assetIndex"]["id"].as_str() {
        let index_path = game_dir
            .join("assets")
            .join("indexes")
            .join(format!("{asset_id}.json"));
        if index_path.is_file() {
            let index_json = read_json_file(&index_path)?;
            let mut obj_safe_dirs = HashMap::new();
            for (rel, expected_size, expected_sha1) in collect_asset_entries(&index_json) {
                let Some(path) = confined_path_cached(&objects_root, &rel, &mut obj_safe_dirs)
                else {
                    continue;
                };
                let Ok(lmeta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                // A symlink is never verified content: remove the link itself,
                // never follow it.
                if lmeta.file_type().is_symlink() {
                    corrupt.push((path, None));
                    continue;
                }
                if !lmeta.is_file() {
                    continue;
                }
                if expected_size > 0 && lmeta.len() != expected_size {
                    corrupt.push((path, Some(expected_sha1)));
                    continue;
                }
                if let Some((mtime_ns, size)) = metadata_identity(&lmeta) {
                    tasks.push(VerifyTask {
                        root_kind: 2,
                        rel,
                        path,
                        expected_sha1,
                        mtime_ns,
                        size,
                    });
                }
            }
        }
    }

    if !tasks.is_empty() {
        let workers = parallel_workers(tasks.len());
        let cursor = AtomicUsize::new(0);
        let outcomes: Vec<(usize, bool)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let tasks_ref = &tasks;
                let cursor_ref = &cursor;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(task) = tasks_ref.get(idx) else {
                            break;
                        };
                        let ok = file_matches_sha1(&task.path, &task.expected_sha1);
                        local.push((idx, ok));
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(tasks.len());
            for h in handles {
                if let Ok(mut chunk) = h.join() {
                    all.append(&mut chunk);
                }
            }
            all
        });

        let mut verified_version = Vec::new();
        let mut verified_libs = Vec::new();
        let mut verified_assets = Vec::new();
        for (idx, ok) in outcomes {
            let task = &tasks[idx];
            if ok {
                let entry = (
                    task.rel.clone(),
                    RuntimeVerifiedEntry {
                        mtime_ns: task.mtime_ns,
                        size: task.size,
                        sha1: task.expected_sha1.clone(),
                        ok: true,
                    },
                );
                match task.root_kind {
                    0 => verified_version.push(entry),
                    1 => verified_libs.push(entry),
                    _ => verified_assets.push(entry),
                }
            } else {
                corrupt.push((task.path.clone(), Some(task.expected_sha1.clone())));
            }
        }
        store_runtime_entries(&version_root, verified_version);
        store_runtime_entries(&libs_root, verified_libs);
        store_runtime_entries(&objects_root, verified_assets);
        flush_runtime_caches();
    }

    Ok(corrupt)
}

fn collect_library_artifacts(version_json: &Value) -> (Vec<Artifact>, Vec<Artifact>) {
    let mut libraries = Vec::new();
    let mut natives = Vec::new();

    let Some(entries) = version_json["libraries"].as_array() else {
        return (libraries, natives);
    };

    for library in entries {
        if !rules_allow(library) {
            continue;
        }

        if let Some(artifact) = artifact_from_library(library) {
            libraries.push(artifact);
        }

        if let Some(classifier) = native_classifier(library) {
            if let Some(artifact) =
                artifact_from_value(&library["downloads"]["classifiers"][classifier])
            {
                natives.push(artifact);
            }
        }
    }

    (libraries, natives)
}

fn collect_asset_entries(index_json: &Value) -> Vec<(String, u64, String)> {
    let Some(objects) = index_json["objects"].as_object() else {
        return Vec::new();
    };
    let mut seen: HashSet<&str> = HashSet::with_capacity(objects.len());
    objects
        .iter()
        .filter(|(name, _)| asset_wanted(name))
        .filter_map(|(_, object)| {
            let hash = object["hash"].as_str()?;
            if !seen.insert(hash) {
                return None;
            }
            let prefix = hash.get(0..2)?;
            let path = format!("{prefix}/{hash}");
            if !crate::installed_files::valid_relative(&path) {
                return None;
            }
            Some((path, object["size"].as_u64().unwrap_or(0), hash.to_string()))
        })
        .collect()
}

#[cfg(test)]
fn collect_asset_artifacts(index_json: &Value) -> Vec<Artifact> {
    let base_url = asset_base_url();
    collect_asset_entries(index_json)
        .into_iter()
        .map(|(path, size, hash)| Artifact {
            url: format!("{base_url}/{path}"),
            path,
            size,
            sha1: Some(hash),
        })
        .collect()
}

/// The index lists ~120 translations (~90 MB); the game only ever loads the selected one.
fn asset_wanted(name: &str) -> bool {
    match name.strip_prefix("minecraft/lang/") {
        Some(lang) => matches!(lang, "en_us.json" | "ru_ru.json" | "uk_ua.json"),
        None => true,
    }
}

fn artifact_from_library(library: &Value) -> Option<Artifact> {
    if let Some(artifact) = artifact_from_value(&library["downloads"]["artifact"]) {
        return Some(artifact);
    }
    // Fabric lists libraries as maven coordinates plus a repository base, with no `downloads` block.
    // The live profile ships per-library hashes (sha1/md5/sha256/sha512); only
    // entries without one (e.g. intermediary) fall back to size/existence.
    let path = maven_path(library["name"].as_str()?)?;
    let base = library["url"].as_str()?.trim_end_matches('/');
    Some(Artifact {
        url: format!("{base}/{path}"),
        path,
        size: library["size"].as_u64().unwrap_or(0),
        sha1: library["sha1"].as_str().map(String::from),
    })
}

/// `group:artifact:version[:classifier]` -> `group/path/artifact/version/artifact-version[-classifier].jar`
fn maven_path(name: &str) -> Option<String> {
    let mut parts = name.split(':');
    let group = parts.next()?.replace('.', "/");
    let artifact = parts.next()?;
    let version = parts.next()?;
    let classifier = parts.next().map_or(String::new(), |c| format!("-{c}"));
    let path = format!("{group}/{artifact}/{version}/{artifact}-{version}{classifier}.jar");
    // The version json is untrusted input that decides where we write files.
    (!path
        .split('/')
        .any(|part| part.is_empty() || part == ".." || part == "."))
    .then_some(path)
}

fn artifact_from_value(value: &Value) -> Option<Artifact> {
    let path = value["path"].as_str()?;
    // Untrusted metadata decides where we write and what we delete: an
    // absolute path or `..` must never become an Artifact. Fabric coordinates
    // get the same treatment in `maven_path`.
    if !crate::installed_files::valid_relative(path) {
        return None;
    }
    let url = value["url"].as_str()?;
    Some(Artifact {
        path: path.to_string(),
        url: url.to_string(),
        size: value["size"].as_u64().unwrap_or(0),
        sha1: value["sha1"].as_str().map(String::from),
    })
}

fn dedupe_artifacts(artifacts: Vec<Artifact>) -> Vec<Artifact> {
    let mut seen = HashSet::new();
    artifacts
        .into_iter()
        .filter(|artifact| seen.insert(artifact.path.clone()))
        .collect()
}

/// The client jar carries a metadata sha1 like every library: a same-size
/// corrupt jar must fail readiness, not just be missing.
fn version_jar_ready(game_dir: &Path, minecraft_version: &str, version_json: &Value) -> bool {
    let jar = version_jar_path(game_dir, minecraft_version);
    if !jar.is_file() {
        return false;
    }
    let client = &version_json["downloads"]["client"];
    match (
        client["url"].as_str(),
        client["size"].as_u64(),
        client["sha1"].as_str(),
    ) {
        (Some(url), Some(size), Some(sha1)) => {
            let root = game_dir.join("versions").join(minecraft_version);
            !artifact_needs_download(
                &root,
                &Artifact {
                    path: format!("{minecraft_version}.jar"),
                    url: url.to_string(),
                    size,
                    sha1: Some(sha1.to_string()),
                },
            )
        }
        // No usable metadata pin: existence is all there is.
        _ => true,
    }
}

fn asset_objects_exist(game_dir: &Path, version_json: &Value) -> bool {
    let Some(asset_id) = version_json["assetIndex"]["id"].as_str() else {
        return false;
    };
    let index_path = game_dir
        .join("assets")
        .join("indexes")
        .join(format!("{asset_id}.json"));
    let Ok(index_json) = read_json_file(&index_path) else {
        return false;
    };

    let entries = collect_asset_entries(&index_json);
    let objects_root = game_dir.join("assets").join("objects");
    all_asset_entries_ready_batch(&objects_root, &entries)
}

const NATIVES_FINGERPRINT_FILE: &str = ".blockfield-natives.json";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct NativesFingerprint {
    sources: Vec<(String, String)>,
    files: Vec<(String, u64)>,
}

fn native_sources_signature(
    game_dir: &Path,
    native_libraries: &[Artifact],
) -> Vec<(String, String)> {
    let libs_dir = game_dir.join("libraries");
    let mut sources: Vec<(String, String)> = native_libraries
        .iter()
        .map(|artifact| {
            let sig = match artifact.sha1.as_deref() {
                Some(sha1) => sha1.to_ascii_lowercase(),
                None => file_identity(&libs_dir.join(&artifact.path))
                    .map(|(m, s)| format!("{m}:{s}"))
                    .unwrap_or_default(),
            };
            (artifact.path.clone(), sig)
        })
        .collect();
    sources.sort();
    sources
}

fn natives_up_to_date(dest_dir: &Path, expected_sources: &[(String, String)]) -> bool {
    let Ok(dir_meta) = std::fs::symlink_metadata(dest_dir) else {
        return false;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return false;
    }
    let Ok(data) = std::fs::read(dest_dir.join(NATIVES_FINGERPRINT_FILE)) else {
        return false;
    };
    let Ok(fp) = serde_json::from_slice::<NativesFingerprint>(&data) else {
        return false;
    };
    if fp.sources != expected_sources {
        return false;
    }
    fp.files.iter().all(|(rel, expected_size)| {
        crate::installed_files::valid_relative(rel)
            && std::fs::symlink_metadata(dest_dir.join(rel)).is_ok_and(|m| {
                !m.file_type().is_symlink() && m.is_file() && m.len() == *expected_size
            })
    })
}

fn extract_native_libraries(
    game_dir: &Path,
    minecraft_version: &str,
    native_libraries: &[Artifact],
) -> Result<(), String> {
    let dest_dir = natives_dir(game_dir, minecraft_version);
    let expected_sources = native_sources_signature(game_dir, native_libraries);
    if natives_up_to_date(&dest_dir, &expected_sources) {
        return Ok(());
    }

    let tracked = crate::installed_files::ExternalInstall::new(
        game_dir,
        &format!("natives/{minecraft_version}"),
    )?;
    if dest_dir.exists() {
        std::fs::remove_dir_all(&dest_dir)
            .map_err(|e| format!("Failed to clear natives dir: {e}"))?;
    }
    std::fs::create_dir_all(&dest_dir).map_err(|e| format!("Failed to create natives dir: {e}"))?;

    let mut created_dirs = HashSet::new();
    created_dirs.insert(dest_dir.clone());
    let mut extracted_files = Vec::new();

    for artifact in native_libraries {
        let path = game_dir.join("libraries").join(&artifact.path);
        let file = std::fs::File::open(&path)
            .map_err(|e| format!("Failed to open native library {}: {e}", path.display()))?;
        let mut archive = zip::ZipArchive::new(std::io::BufReader::with_capacity(256 * 1024, file))
            .map_err(|e| format!("Failed to read native library {}: {e}", path.display()))?;

        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| format!("Native library entry {i} error: {e}"))?;
            // Entries are always written as fresh regular files without their stored mode, so
            // links are never created and SUID/SGID bits are never applied.
            if entry.is_dir() || entry.is_symlink() {
                continue;
            }

            let name = entry
                .name()
                .map_err(|e| format!("Native library entry {i} name error: {e}"))?
                .replace('\\', "/");
            if name.starts_with("META-INF/")
                || name.starts_with('/')
                || name.contains("..")
                || name.contains(':')
            {
                continue;
            }

            let dest = dest_dir.join(&name);
            if let Some(parent) = dest.parent() {
                if created_dirs.insert(parent.to_path_buf()) {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
                }
            }
            let out = std::fs::File::create(&dest)
                .map_err(|e| format!("Failed to create native {}: {e}", dest.display()))?;
            let mut writer = std::io::BufWriter::with_capacity(64 * 1024, out);
            let copied = std::io::copy(&mut entry, &mut writer)
                .map_err(|e| format!("Failed to extract native {}: {e}", dest.display()))?;
            std::io::Write::flush(&mut writer)
                .map_err(|e| format!("Failed to flush native {}: {e}", dest.display()))?;
            extracted_files.push((name, copied));
        }
    }

    let fp = NativesFingerprint {
        sources: expected_sources,
        files: extracted_files,
    };
    if let Ok(bytes) = serde_json::to_vec(&fp) {
        let _ = std::fs::write(dest_dir.join(NATIVES_FINGERPRINT_FILE), bytes);
    }

    tracked.finish_tree(&dest_dir)
}

fn build_classpath(
    game_dir: &Path,
    minecraft_version: &str,
    vanilla_json: &Value,
    loader_json: Option<&Value>,
) -> String {
    let mut artifacts = collect_library_artifacts(vanilla_json).0;
    if let Some(loader_json) = loader_json {
        artifacts.extend(collect_library_artifacts(loader_json).0);
    }
    artifacts = dedupe_artifacts(artifacts);

    let mut paths: Vec<String> = artifacts
        .into_iter()
        .map(|artifact| {
            game_dir
                .join("libraries")
                .join(artifact.path)
                .to_string_lossy()
                .to_string()
        })
        .collect();
    paths.push(
        version_jar_path(game_dir, minecraft_version)
            .to_string_lossy()
            .to_string(),
    );

    paths.join(classpath_separator())
}

fn collect_arguments(version_json: &Value, kind: &str) -> Vec<String> {
    if let Some(arguments) = version_json["arguments"][kind].as_array() {
        let mut out = Vec::new();
        for argument in arguments {
            push_argument_value(argument, &mut out);
        }
        return out;
    }

    if kind == "game" {
        if let Some(legacy) = version_json["minecraftArguments"].as_str() {
            return legacy.split_whitespace().map(String::from).collect();
        }
    }

    Vec::new()
}

fn push_argument_value(argument: &Value, out: &mut Vec<String>) {
    if let Some(value) = argument.as_str() {
        out.push(value.to_string());
        return;
    }

    if !argument.is_object() || !rules_allow(argument) {
        return;
    }

    let value = &argument["value"];
    if let Some(value) = value.as_str() {
        out.push(value.to_string());
    } else if let Some(values) = value.as_array() {
        out.extend(values.iter().filter_map(|v| v.as_str().map(String::from)));
    }
}

fn launch_vars(
    game_dir: &Path,
    minecraft_version: &str,
    version_name: &str,
    asset_index: &str,
    classpath: &str,
    identity: &GameIdentity,
    launcher_version: &str,
) -> HashMap<String, String> {
    let game_dir = game_dir.to_string_lossy().to_string();
    let assets_dir = PathBuf::from(&game_dir)
        .join("assets")
        .to_string_lossy()
        .to_string();
    let libraries_dir = PathBuf::from(&game_dir)
        .join("libraries")
        .to_string_lossy()
        .to_string();
    let natives_dir = natives_dir(Path::new(&game_dir), minecraft_version)
        .to_string_lossy()
        .to_string();
    HashMap::from([
        ("auth_player_name".to_string(), identity.username.clone()),
        ("auth_uuid".to_string(), identity.uuid.replace('-', "")),
        (
            "auth_access_token".to_string(),
            identity.access_token.clone(),
        ),
        ("clientid".to_string(), "0".to_string()),
        ("auth_xuid".to_string(), "0".to_string()),
        ("user_type".to_string(), "msa".to_string()),
        ("user_properties".to_string(), "{}".to_string()),
        ("version_name".to_string(), version_name.to_string()),
        ("version_type".to_string(), "release".to_string()),
        ("game_directory".to_string(), game_dir),
        ("assets_root".to_string(), assets_dir),
        ("assets_index_name".to_string(), asset_index.to_string()),
        ("library_directory".to_string(), libraries_dir),
        ("natives_directory".to_string(), natives_dir),
        ("classpath".to_string(), classpath.to_string()),
        (
            "classpath_separator".to_string(),
            classpath_separator().to_string(),
        ),
        ("launcher_name".to_string(), launcher_name().to_string()),
        ("launcher_version".to_string(), launcher_version.to_string()),
        ("quickPlayPath".to_string(), "".to_string()),
    ])
}

fn expand_placeholders(input: &str, vars: &HashMap<String, String>) -> Result<String, String> {
    if !input.contains("${") {
        return Ok(input.to_string());
    }
    let mut expanded = input.to_string();
    for (key, value) in vars {
        if expanded.contains("${") {
            expanded = expanded.replace(&format!("${{{key}}}"), value);
        } else {
            break;
        }
    }

    if expanded.contains("${") {
        return Err(format!("Unresolved launch placeholder: {expanded}"));
    }

    Ok(expanded)
}

fn rules_allow(value: &Value) -> bool {
    let Some(rules) = value["rules"].as_array() else {
        return true;
    };

    let mut allowed = false;
    for rule in rules {
        if rule_matches(rule) {
            allowed = rule["action"].as_str() == Some("allow");
        }
    }
    allowed
}

fn rule_matches(rule: &Value) -> bool {
    if let Some(os) = rule["os"].as_object() {
        if let Some(name) = os.get("name").and_then(Value::as_str) {
            if name != current_os_name() {
                return false;
            }
        }

        if let Some(arch) = os.get("arch").and_then(Value::as_str) {
            if arch == "x86" && std::env::consts::ARCH != "x86" {
                return false;
            }
        }
    }

    if rule["features"].is_object() {
        return false;
    }

    true
}

fn native_classifier(library: &Value) -> Option<String> {
    let natives = library["natives"].as_object()?;
    let classifier = natives.get(current_os_name())?.as_str()?;
    Some(classifier.replace("${arch}", native_arch_suffix()))
}

fn read_json_file(path: &Path) -> Result<Value, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("Failed to parse {}: {e}", path.display()))
}

fn version_json_path(game_dir: &Path, version: &str) -> PathBuf {
    game_dir
        .join("versions")
        .join(version)
        .join(format!("{version}.json"))
}

fn version_jar_path(game_dir: &Path, version: &str) -> PathBuf {
    game_dir
        .join("versions")
        .join(version)
        .join(format!("{version}.jar"))
}

fn natives_dir(game_dir: &Path, minecraft_version: &str) -> PathBuf {
    game_dir.join("natives").join(minecraft_version)
}

fn current_os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

fn native_arch_suffix() -> &'static str {
    if cfg!(target_pointer_width = "64") {
        "64"
    } else {
        "32"
    }
}

fn classpath_separator() -> &'static str {
    if cfg!(windows) {
        ";"
    } else {
        ":"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `BLOCKFIELD_MOJANG_MANIFEST_URL` / `BLOCKFIELD_FABRIC_META_URL` are
    /// process-global: a parallel test would read another test's URL (or see
    /// it removed) mid-`heal`, fetching the wrong local server or the real
    /// network. Tests that set these vars, or read them via
    /// `prepare_download_plan` / `heal_runtime_manifests` /
    /// `ensure_loader_profile`, hold this lock for the whole test.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn runtime_plan_counts_missing_client_libraries_and_assets_once() {
        let _env = ENV_LOCK.lock().await;
        let _cache = RUNTIME_CACHE_LOCK.lock().await;
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let root =
            std::env::temp_dir().join(format!("blockfield-runtime-plan-{}", std::process::id()));
        let version = "1.20.1";
        let client = vec![1u8; 10];
        let lib = vec![2u8; 20];
        let asset = vec![3u8; 30];
        let lang = vec![4u8; 5];
        let asset_hash = hex(&asset);
        let lang_hash = hex(&lang);
        let version_path = version_json_path(&root, version);
        let index_path = root.join("assets/indexes/test.json");
        std::fs::create_dir_all(version_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(index_path.parent().unwrap()).unwrap();
        std::fs::write(
            &version_path,
            serde_json::to_vec(&serde_json::json!({
                "downloads": { "client": {
                    "url": "https://example.invalid/client.jar",
                    "size": client.len(),
                    "sha1": hex(&client),
                } },
                "libraries": [{
                    "downloads": { "artifact": {
                        "path": "com/example/lib.jar",
                        "url": "https://example.invalid/lib.jar",
                        "size": lib.len(),
                        "sha1": hex(&lib),
                    }}
                }],
                "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &index_path,
            serde_json::to_vec(&serde_json::json!({
                "objects": {
                    "test": { "hash": asset_hash, "size": asset.len() },
                    "test-copy": { "hash": asset_hash, "size": asset.len() },
                    "minecraft/lang/ru_ru.json": { "hash": lang_hash, "size": lang.len() },
                    "minecraft/lang/de_de.json": { "hash": "eeff", "size": 500 }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            prepare_download_plan(&root, version, None).await.unwrap(),
            65
        );

        let files = [
            (root.join("versions/1.20.1/1.20.1.jar"), client),
            (root.join("libraries/com/example/lib.jar"), lib),
            (
                root.join("assets/objects")
                    .join(format!("{}/{}", &asset_hash[..2], asset_hash)),
                asset,
            ),
            (
                root.join("assets/objects")
                    .join(format!("{}/{}", &lang_hash[..2], lang_hash)),
                lang,
            ),
        ];
        for (path, contents) in &files {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        assert_eq!(
            prepare_download_plan(&root, version, None).await.unwrap(),
            0
        );

        std::fs::write(&files[2].0, b"partial").unwrap();
        assert_eq!(
            prepare_download_plan(&root, version, None).await.unwrap(),
            30
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn raknet_quick_play_address_is_a_single_unchanged_argument() {
        let root =
            std::env::temp_dir().join(format!("blockfield_raknet_args_{}", std::process::id()));
        let version = "1.21.1";
        let dir = root.join("versions").join(version);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{version}.json")),
            r#"{"mainClass":"net.minecraft.client.main.Main","libraries":[],"arguments":{"game":[],"jvm":[]}}"#).unwrap();
        let identity = crate::account::GameIdentity {
            username: "TransportTest".into(),
            uuid: "00000000000000000000000000000000".into(),
            access_token: "test".into(),
        };
        let server = "raknet;play.blockfield.pro:25566";
        let args = build_launch_args(&root, 1024, version, None, &identity, Some(server), "9.9.9")
            .unwrap();
        assert_eq!(&args[args.len() - 2..], &["--quickPlayMultiplayer", server]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launcher_version_comes_from_the_caller() {
        let root = std::env::temp_dir().join(format!(
            "blockfield_launcher_version_{}",
            std::process::id()
        ));
        let version = "1.21.1";
        let dir = root.join("versions").join(version);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{version}.json")),
            r#"{"mainClass":"net.minecraft.client.main.Main","libraries":[],"arguments":{"game":[],"jvm":["-Dminecraft.launcher.version=${launcher_version}"]}}"#).unwrap();
        let identity = crate::account::GameIdentity {
            username: "VersionTest".into(),
            uuid: "00000000000000000000000000000000".into(),
            access_token: "test".into(),
        };
        let args = build_launch_args(&root, 1024, version, None, &identity, None, "9.9.9").unwrap();
        assert!(
            args.iter()
                .any(|arg| arg == "-Dminecraft.launcher.version=9.9.9"),
            "{args:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn profiles_use_separate_game_arguments_and_quick_play_targets() {
        let scratch = tempfile::tempdir().unwrap();
        let mut config = launcher_core::config::LauncherConfig {
            game_dir: scratch.path().join("game").to_string_lossy().into_owned(),
            workshop_game_dir: scratch
                .path()
                .join("workshop")
                .to_string_lossy()
                .into_owned(),
            workshop_server: "raknet;workshop.example:25566".into(),
            ..launcher_core::config::LauncherConfig::default()
        };
        let identity = crate::account::GameIdentity {
            username: "ProfileTest".into(),
            uuid: "00000000000000000000000000000000".into(),
            access_token: "fake-test-session".into(),
        };
        for (profile, expected_target) in [
            (
                launcher_core::config::ClientProfile::Game,
                "raknet;game.example:25566",
            ),
            (
                launcher_core::config::ClientProfile::Workshop,
                "raknet;workshop.example:25566",
            ),
        ] {
            config.active_profile = profile;
            let active = config.active();
            let root = Path::new(&active.game_dir);
            let version = "1.21.1";
            let directory = root.join("versions").join(version);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(format!("{version}.json")), r#"{"mainClass":"net.minecraft.client.main.Main","libraries":[],"arguments":{"game":["--gameDir","${game_directory}"],"jvm":[]}}"#).unwrap();
            let target = active.target("raknet;game.example:25566").unwrap();
            let args = build_launch_args(
                root,
                4096,
                version,
                None,
                &identity,
                target.as_deref(),
                "9.9.9",
            )
            .unwrap();
            let game_directory_arg = args.iter().position(|arg| arg == "--gameDir").unwrap();
            assert_eq!(args[game_directory_arg + 1], active.game_dir);
            assert_eq!(
                &args[args.len() - 2..],
                &["--quickPlayMultiplayer", expected_target]
            );
        }
    }

    #[test]
    fn fabric_maven_libraries_resolve_to_repository_paths() {
        let json = serde_json::json!({"libraries": [
            {"name": "org.ow2.asm:asm:9.10.1", "url": "https://maven.fabricmc.net/", "size": 126151},
            {"name": "net.fabricmc:fabric-loader:0.19.3", "url": "https://maven.fabricmc.net/"},
            {"name": "no-coordinates", "url": "https://maven.fabricmc.net/"},
            {"name": "a:b:../../evil", "url": "https://maven.fabricmc.net/"}
        ]});

        let (libraries, _) = collect_library_artifacts(&json);
        let paths: Vec<_> = libraries.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "org/ow2/asm/asm/9.10.1/asm-9.10.1.jar",
                "net/fabricmc/fabric-loader/0.19.3/fabric-loader-0.19.3.jar"
            ]
        );
        assert_eq!(
            libraries[0].url,
            "https://maven.fabricmc.net/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar"
        );
        assert_eq!(libraries[0].size, 126151);
        // No size in the profile json: artifact_needs_download falls back to an existence check.
        assert_eq!(libraries[1].size, 0);
        assert_eq!(
            loader_version_id("1.21.1", "0.19.3"),
            "fabric-loader-0.19.3-1.21.1"
        );
    }

    #[test]
    fn has_launch_dependencies_passes_when_no_native_libraries() {
        let root = std::env::temp_dir().join("blockfield_has_launch_deps_test");
        let _ = std::fs::remove_dir_all(&root);
        let version = "1.21.1";
        let v_dir = root.join("versions").join(version);
        std::fs::create_dir_all(&v_dir).unwrap();
        std::fs::write(
            v_dir.join(format!("{version}.json")),
            serde_json::to_vec(&serde_json::json!({
                "libraries": [],
                "assetIndex": { "id": "test" }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(v_dir.join(format!("{version}.jar")), b"test").unwrap();
        let idx_dir = root.join("assets").join("indexes");
        std::fs::create_dir_all(&idx_dir).unwrap();
        std::fs::write(
            idx_dir.join("test.json"),
            serde_json::to_vec(&serde_json::json!({ "objects": {} })).unwrap(),
        )
        .unwrap();

        assert!(has_launch_dependencies(&root, version, None));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_extraction_writes_only_plain_files_inside_the_natives_dir() {
        use std::io::Write;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("game");
        let jar = root.join("libraries/natives.jar");
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        writer
            .add_symlink("link", "../../../evil", options)
            .unwrap();
        for name in ["../evil", "C:/evil", "META-INF/evil"] {
            writer.start_file(name, options).unwrap();
            writer.write_all(b"bad").unwrap();
        }
        writer
            .start_file("lib.so", options.unix_permissions(0o6755))
            .unwrap();
        writer.write_all(b"native").unwrap();
        // A later entry through the skipped link name must not escape either.
        writer.start_file("link/escaped", options).unwrap();
        writer.write_all(b"bad").unwrap();
        writer.finish().unwrap();

        let artifact = Artifact {
            path: "natives.jar".into(),
            url: String::new(),
            size: 0,
            sha1: None,
        };
        extract_native_libraries(&root, "1.21.1", &[artifact]).unwrap();

        let natives = natives_dir(&root, "1.21.1");
        let lib = natives.join("lib.so");
        assert_eq!(std::fs::read(&lib).unwrap(), b"native");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&lib).unwrap().permissions().mode() & 0o6000,
                0
            );
        }
        assert!(std::fs::symlink_metadata(natives.join("link"))
            .map(|meta| meta.is_dir())
            .unwrap_or(true));
        assert!(!natives.join("META-INF").exists());
        assert!(!scratch.path().join("evil").exists());
        assert!(!root.join("evil").exists());
        assert!(!root.join("natives/evil").exists());
    }

    #[test]
    fn fabric_library_hashes_are_used_when_present() {
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let json = serde_json::json!({"libraries": [
            {"name": "org.ow2.asm:asm:9.10.1", "url": "https://maven.fabricmc.net/",
             "size": 7, "sha1": hex(b"correct")},
            {"name": "net.fabricmc:intermediary:1.21.1", "url": "https://maven.fabricmc.net/"}
        ]});

        let (libraries, _) = collect_library_artifacts(&json);
        assert_eq!(libraries.len(), 2);
        assert_eq!(libraries[0].sha1.as_deref(), Some(hex(b"correct").as_str()));
        // The intermediary entry ships no hash: size/existence is all there is.
        assert_eq!(libraries[1].sha1, None);

        // Executed loader code with a same-size corruption must not verify.
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("asm-9.10.1.jar.part");
        std::fs::write(&partial, b"corrupt").unwrap();
        assert!(verify_downloaded_hash(&partial, &libraries[0], "asm").is_err());
    }

    #[test]
    fn heal_corrupt_runtime_files_removes_mismatches() {
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let version = "1.20.1";
        let version_dir = root.join("versions").join(version);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join(format!("{version}.json")),
            serde_json::to_vec(&serde_json::json!({
                "downloads": { "client": {
                    "url": "https://example.invalid/client.jar",
                    "size": 7,
                    "sha1": hex(b"correct")
                }},
                "libraries": [],
                "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
            }))
            .unwrap(),
        )
        .unwrap();
        let jar = version_dir.join(format!("{version}.jar"));
        std::fs::write(&jar, b"corrupt").unwrap();
        let healed = heal_corrupt_runtime_files(root, version, None).unwrap();
        assert_eq!(healed, vec![jar.clone()]);
        assert!(!jar.exists());
        assert!(heal_corrupt_runtime_files(root, version, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn unremovable_corrupt_file_fails_closed() {
        // `remove_file` on a non-empty directory fails on Linux and Windows
        // alike (unlike permission bits, which Windows ignores), so this pins
        // the fail-closed delete path on both CI targets.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("game");
        std::fs::create_dir_all(&root).unwrap();
        let blocked = root.join("libraries").join("blocked.jar");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("child"), b"x").unwrap();
        let error = super::remove_corrupt_file(&root, &blocked).unwrap_err();
        assert!(
            error.contains("Не удалось удалить"),
            "unexpected error: {error}"
        );
        assert!(blocked.exists());
        // A path outside the game dir never reports `Ok` either.
        let outside = dir.path().join("outside.jar");
        let error = super::remove_corrupt_file(&root, &outside).unwrap_err();
        assert!(
            error.contains("вне игровой папки"),
            "unexpected error: {error}"
        );
        // A file that vanished between scan and delete counts as healed.
        let missing = root.join("libraries").join("gone.jar");
        assert_eq!(
            super::remove_corrupt_file(&root, &missing).unwrap(),
            missing
        );
    }

    #[tokio::test]
    async fn corrupt_runtime_manifests_heal_by_redownload() {
        let _env = ENV_LOCK.lock().await;
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        // Bind first so the version json can point at the real index URL.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let index_json = br#"{"objects":{}}"#.to_vec();
        let version_json = serde_json::to_vec(&serde_json::json!({
            "downloads": { "client": {
                "url": "https://example.invalid/client.jar", "size": 1 }},
            "libraries": [],
            "assetIndex": {
                "id": "test",
                "url": format!("http://{address}/index.json"),
                "sha1": hex(&index_json)
            }
        }))
        .unwrap();
        let manifest = format!(
            r#"{{"versions":[{{"id":"1.20.1","url":"http://{address}/v.json","sha1":"{}"}}]}}"#,
            hex(&version_json)
        )
        .into_bytes();
        let bodies = vec![manifest, version_json.clone(), index_json.clone()];
        std::thread::spawn(move || {
            for (body, mut stream) in bodies
                .into_iter()
                .zip(listener.incoming().take(3).flatten())
            {
                use std::io::{Read, Write};
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        unsafe {
            std::env::set_var(
                "BLOCKFIELD_MOJANG_MANIFEST_URL",
                format!("http://{address}/manifest.json"),
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let version_dir = root.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(version_dir.join("1.20.1.json"), b"truncated{").unwrap();
        let index_path = root.join("assets").join("indexes").join("test.json");
        std::fs::create_dir_all(index_path.parent().unwrap()).unwrap();
        std::fs::write(&index_path, b"stale{}").unwrap();

        heal_runtime_manifests(root, "1.20.1").await.unwrap();
        unsafe {
            std::env::remove_var("BLOCKFIELD_MOJANG_MANIFEST_URL");
        }
        assert_eq!(
            std::fs::read(version_dir.join("1.20.1.json")).unwrap(),
            version_json
        );
        assert_eq!(std::fs::read(&index_path).unwrap(), index_json);
    }

    #[test]
    fn runtime_artifacts_keep_trusted_hashes() {
        let value = serde_json::json!({
            "path": "com/example/lib.jar",
            "url": "https://example.invalid/lib.jar",
            "size": 20,
            "sha1": "abc123"
        });
        let artifact = artifact_from_value(&value).unwrap();
        assert_eq!(artifact.sha1.as_deref(), Some("abc123"));

        let index = serde_json::json!({ "objects": {
            "file": { "hash": "aabbcc", "size": 3 }
        }});
        let assets = collect_asset_artifacts(&index);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].sha1.as_deref(), Some("aabbcc"));
    }

    #[test]
    fn same_size_corrupt_runtime_file_is_detected() {
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let version = "1.20.1";
        let version_dir = root.join("versions").join(version);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join(format!("{version}.json")),
            serde_json::to_vec(&serde_json::json!({
                "downloads": { "client": {
                    "url": "https://example.invalid/client.jar",
                    "size": 7,
                    "sha1": hex(b"correct")
                }},
                "libraries": [{
                    "downloads": { "artifact": {
                        "path": "com/example/lib.jar",
                        "url": "https://example.invalid/lib.jar",
                        "size": 7,
                        "sha1": hex(b"correct")
                    }}
                }],
                "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
            }))
            .unwrap(),
        )
        .unwrap();
        let index_dir = root.join("assets").join("indexes");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(
            index_dir.join("test.json"),
            serde_json::to_vec(&serde_json::json!({ "objects": {
                "file": { "hash": hex(b"correct"), "size": 7 }
            }}))
            .unwrap(),
        )
        .unwrap();

        // Same byte sizes, wrong bytes: size-only checks call this healthy.
        let jar = version_dir.join(format!("{version}.jar"));
        let lib = root.join("libraries/com/example/lib.jar");
        let asset = root.join("assets/objects").join(format!(
            "{}/{}",
            &hex(b"correct")[..2],
            hex(b"correct")
        ));
        for path in [&jar, &lib, &asset] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"corrupt").unwrap();
        }
        let corrupt = find_corrupt_runtime_files(root, version, None).unwrap();
        assert_eq!(corrupt.len(), 3);

        for path in [&jar, &lib, &asset] {
            std::fs::write(path, b"correct").unwrap();
        }
        assert!(find_corrupt_runtime_files(root, version, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn downloaded_hash_check_rejects_same_size_mismatch() {
        use sha1::Digest as _;
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("lib.jar.part");
        std::fs::write(&partial, b"corrupt").unwrap();
        let artifact = Artifact {
            path: "lib.jar".into(),
            url: "https://example.invalid/lib.jar".into(),
            size: 7,
            sha1: Some(crate::download::hex_digest(&sha1::Sha1::digest(b"correct"))),
        };
        assert!(verify_downloaded_hash(&partial, &artifact, "lib").is_err());
        assert!(!partial.exists());
        std::fs::write(&partial, b"correct").unwrap();
        assert!(verify_downloaded_hash(&partial, &artifact, "lib").is_ok());
    }

    #[test]
    fn loader_profile_valid_rejects_truncated_and_wrong_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        assert!(!loader_profile_valid(&path));
        std::fs::write(&path, r#"{"id": "fabric-loader-0.19.3-1.21.1", "trunca"#).unwrap();
        assert!(!loader_profile_valid(&path));
        std::fs::write(&path, r#"{"id": "fabric-loader-0.19.3-1.21.1"}"#).unwrap();
        assert!(!loader_profile_valid(&path));
        std::fs::write(
            &path,
            r#"{"id": "fabric-loader-0.19.3-1.21.1", "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient"}"#,
        )
        .unwrap();
        assert!(loader_profile_valid(&path));
    }

    #[tokio::test]
    async fn corrupt_loader_profile_is_refreshed_not_accepted() {
        let _env = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Closed port: the refresh attempt must fail loudly instead of Ok.
        unsafe {
            std::env::set_var("BLOCKFIELD_FABRIC_META_URL", "http://127.0.0.1:9");
        }
        let id = loader_version_id("1.21.1", "0.19.3");
        let path = version_json_path(root, &id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"id": "truncated"#).unwrap();
        let result = ensure_loader_profile(root, "1.21.1", "0.19.3").await;
        unsafe {
            std::env::remove_var("BLOCKFIELD_FABRIC_META_URL");
        }
        assert!(result.is_err());
        // A valid profile still returns early without any network.
        std::fs::write(
            &path,
            r#"{"id": "fabric-loader-0.19.3-1.21.1", "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient"}"#,
        )
        .unwrap();
        assert!(ensure_loader_profile(root, "1.21.1", "0.19.3")
            .await
            .is_ok());
    }

    fn serve_flaky_then_ok() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for (attempt, mut stream) in listener.incoming().take(2).flatten().enumerate() {
                use std::io::{Read, Write};
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let (status, body) = if attempt == 0 {
                    ("500 Internal Server Error", "boom")
                } else {
                    ("200 OK", r#"{"ok":true}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{address}/version.json")
    }

    #[tokio::test]
    async fn metadata_fetch_retries_transient_failure() {
        let url = serve_flaky_then_ok();
        let json = fetch_json(&url).await.unwrap();
        assert_eq!(json["ok"], true);
    }

    #[test]
    fn manifest_paths_escaping_the_game_dir_are_never_deleted() {
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("game");
        let version = "1.20.1";
        let version_dir = root.join("versions").join(version);
        std::fs::create_dir_all(&version_dir).unwrap();
        // A real file outside libraries/ that a `..` path would resolve to.
        let victim = root.join("traversal-victim.txt");
        std::fs::write(&victim, b"corrupt").unwrap();
        std::fs::write(
            version_dir.join(format!("{version}.json")),
            serde_json::to_vec(&serde_json::json!({
                "downloads": { "client": {
                    "url": "https://example.invalid/client.jar",
                    "size": 7,
                    "sha1": hex(b"correct")
                }},
                "libraries": [{
                    "downloads": { "artifact": {
                        "path": "../traversal-victim.txt",
                        "url": "https://example.invalid/evil.jar",
                        "size": 7,
                        "sha1": hex(b"correct")
                    }}
                }, {
                    "downloads": { "artifact": {
                        "path": "/abs/evil.jar",
                        "url": "https://example.invalid/evil2.jar",
                        "size": 7,
                        "sha1": hex(b"correct")
                    }}
                }],
                "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
            }))
            .unwrap(),
        )
        .unwrap();
        let index_dir = root.join("assets").join("indexes");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(
            index_dir.join("test.json"),
            serde_json::to_vec(&serde_json::json!({ "objects": {
                "evil": { "hash": "../traversal-victim", "size": 7 }
            }}))
            .unwrap(),
        )
        .unwrap();

        // Nothing escapes: no finding reported, victim untouched.
        assert!(find_corrupt_runtime_files(&root, version, None)
            .unwrap()
            .is_empty());
        assert_eq!(std::fs::read(&victim).unwrap(), b"corrupt");
        // Constructors reject directly.
        for bad in ["../x.jar", "/abs/x.jar", "a/../../x.jar", ""] {
            let value = serde_json::json!({
                "path": bad, "url": "https://example.invalid/x.jar", "size": 1
            });
            assert!(artifact_from_value(&value).is_none(), "{bad}");
        }
        let index = serde_json::json!({ "objects": {
            "evil": { "hash": "../traversal-victim", "size": 7 }
        }});
        assert!(collect_asset_artifacts(&index).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_versions_dir_cannot_pull_deletes_outside() {
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("game");
        let version = "1.20.1";
        std::fs::create_dir_all(&root).unwrap();
        // Real layout outside the game dir; versions/ inside it is a symlink.
        let outside = scratch.path().join("outside");
        let over = outside.join("versions").join(version);
        std::fs::create_dir_all(&over).unwrap();
        std::fs::write(over.join(format!("{version}.jar")), b"corrupt").unwrap();
        std::fs::write(
            over.join(format!("{version}.json")),
            serde_json::to_vec(&serde_json::json!({
                "downloads": { "client": {
                    "url": "https://example.invalid/client.jar",
                    "size": 7,
                    "sha1": hex(b"correct")
                }},
                "libraries": [],
                "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
            }))
            .unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.join("versions"), root.join("versions")).unwrap();

        // The client jar behind the linked dir is never reported or deleted.
        let corrupt = find_corrupt_runtime_files(&root, version, None).unwrap();
        assert!(corrupt.is_empty(), "escape reported: {corrupt:?}");
        let removed = heal_corrupt_runtime_files(&root, version, None).unwrap();
        assert!(removed.is_empty());
        assert_eq!(
            std::fs::read(over.join(format!("{version}.jar"))).unwrap(),
            b"corrupt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_library_dir_cannot_pull_deletes_outside() {
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("game");
        let version = "1.20.1";
        let version_dir = root.join("versions").join(version);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join(format!("{version}.json")),
            serde_json::to_vec(&serde_json::json!({
                "downloads": { "client": {
                    "url": "https://example.invalid/client.jar",
                    "size": 7,
                    "sha1": hex(b"correct")
                }},
                "libraries": [
                    { "downloads": { "artifact": {
                        "path": "evil/real.jar",
                        "url": "https://example.invalid/evil.jar",
                        "size": 7,
                        "sha1": hex(b"correct")
                    }}},
                    { "downloads": { "artifact": {
                        "path": "link.jar",
                        "url": "https://example.invalid/link.jar",
                        "size": 7,
                        "sha1": hex(b"correct")
                    }}}
                ],
                "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
            }))
            .unwrap(),
        )
        .unwrap();
        let index_dir = root.join("assets").join("indexes");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(index_dir.join("test.json"), r#"{"objects": {}}"#).unwrap();

        // Outside dir with a real jar of wrong bytes; a symlinked dir inside
        // libraries/ points at it.
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("real.jar"), b"corrupt").unwrap();
        let libs = root.join("libraries");
        std::fs::create_dir_all(&libs).unwrap();
        std::os::unix::fs::symlink(&outside, libs.join("evil")).unwrap();
        // A symlinked file target: the link itself, never its content.
        std::os::unix::fs::symlink(outside.join("real.jar"), libs.join("link.jar")).unwrap();

        assert!(confined_path(&libs, "evil/real.jar").is_none());
        assert!(confined_path(&libs, "link.jar").is_some());
        assert!(confined_path(&libs, "../x").is_none());

        // Only the link is reported; the file behind the linked dir is not.
        let corrupt = find_corrupt_runtime_files(&root, version, None).unwrap();
        assert_eq!(corrupt, vec![libs.join("link.jar")]);
        heal_corrupt_runtime_files(&root, version, None).unwrap();
        // The link is gone, the outside file survives untouched.
        assert!(std::fs::symlink_metadata(libs.join("link.jar")).is_err());
        assert_eq!(std::fs::read(outside.join("real.jar")).unwrap(), b"corrupt");
    }

    #[tokio::test]
    async fn heal_rejects_metadata_that_misses_its_pin() {
        let _env = ENV_LOCK.lock().await;
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        // The manifest pins GOOD bytes, but the endpoint serves different,
        // still-parseable STALE bytes (stale CDN object).
        let good = serde_json::to_vec(&serde_json::json!({
            "downloads": { "client": {
                "url": "https://example.invalid/client.jar", "size": 1 }},
            "libraries": [],
            "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
        }))
        .unwrap();
        let stale = br#"{"downloads":{},"libraries":[]}"#.to_vec();
        let manifest = format!(
            r#"{{"versions":[{{"id":"1.20.1","url":"http://{address}/v.json","sha1":"{}"}}]}}"#,
            hex(&good)
        )
        .into_bytes();
        let bodies = vec![manifest, stale];
        std::thread::spawn(move || {
            for (body, mut stream) in bodies
                .into_iter()
                .zip(listener.incoming().take(2).flatten())
            {
                use std::io::{Read, Write};
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        unsafe {
            std::env::set_var(
                "BLOCKFIELD_MOJANG_MANIFEST_URL",
                format!("http://{address}/manifest.json"),
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let version_dir = root.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        let local = version_dir.join("1.20.1.json");
        std::fs::write(&local, b"old{}").unwrap();

        let result = heal_runtime_manifests(root, "1.20.1").await;
        unsafe {
            std::env::remove_var("BLOCKFIELD_MOJANG_MANIFEST_URL");
        }
        // Fails closed: error, and the previous file survives untouched.
        assert!(result.is_err());
        assert_eq!(std::fs::read(&local).unwrap(), b"old{}");
    }

    static RUNTIME_CACHE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn touch_mtime(path: &std::path::Path) {
        // Real corruption lands long after install; pin a distinct mtime so the
        // verified-marker cache cannot match a stale entry where filesystem
        // timestamp granularity is coarse.
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
    }

    #[test]
    fn same_size_corrupt_runtime_file_fails_readiness_probe() {
        let _cache = RUNTIME_CACHE_LOCK.blocking_lock();
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let version = "1.20.1";
        let digest = hex(b"correct");
        let version_dir = root.join("versions").join(version);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join(format!("{version}.json")),
            serde_json::to_vec(&serde_json::json!({
                "downloads": { "client": {
                    "url": "https://example.invalid/client.jar",
                    "size": 7,
                    "sha1": digest
                }},
                "libraries": [{
                    "downloads": { "artifact": {
                        "path": "com/example/lib.jar",
                        "url": "https://example.invalid/lib.jar",
                        "size": 7,
                        "sha1": digest
                    }}
                }],
                "assetIndex": { "id": "test", "url": "https://example.invalid/assets.json" }
            }))
            .unwrap(),
        )
        .unwrap();
        let index_dir = root.join("assets").join("indexes");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(
            index_dir.join("test.json"),
            serde_json::to_vec(&serde_json::json!({ "objects": {
                "file": { "hash": digest, "size": 7 }
            }}))
            .unwrap(),
        )
        .unwrap();
        let jar = version_dir.join(format!("{version}.jar"));
        let lib = root.join("libraries/com/example/lib.jar");
        let asset = root
            .join("assets/objects")
            .join(format!("{}/{}", &digest[..2], digest));
        for path in [&jar, &lib, &asset] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"correct").unwrap();
        }
        assert!(has_launch_dependencies(root, version, None));

        // Same byte sizes, wrong bytes: a size-only probe calls each of these healthy.
        for path in [&jar, &lib, &asset] {
            std::fs::write(path, b"corrupt").unwrap();
            touch_mtime(path);
            assert!(
                !has_launch_dependencies(root, version, None),
                "{} must fail the probe",
                path.display()
            );
            std::fs::write(path, b"correct").unwrap();
            touch_mtime(path);
        }
        assert!(has_launch_dependencies(root, version, None));
    }

    #[test]
    fn uncached_same_size_corruption_needs_download() {
        let _cache = RUNTIME_CACHE_LOCK.blocking_lock();
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("libraries");
        std::fs::create_dir_all(&root).unwrap();
        let digest = hex(b"correct");
        let artifact = Artifact {
            path: "com/example/lib.jar".into(),
            url: "https://example.invalid/lib.jar".into(),
            size: 7,
            sha1: Some(digest),
        };
        assert!(artifact_needs_download(&root, &artifact));
        let path = root.join(&artifact.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Same size, wrong bytes, never verified: the planner must not skip it.
        std::fs::write(&path, b"corrupt").unwrap();
        assert!(artifact_needs_download(&root, &artifact));
        std::fs::write(&path, b"correct").unwrap();
        touch_mtime(&path);
        assert!(!artifact_needs_download(&root, &artifact));
    }

    #[test]
    fn verifying_pass_stages_in_memory_and_flushes_once() {
        let _cache = RUNTIME_CACHE_LOCK.blocking_lock();
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("libraries");
        std::fs::create_dir_all(&root).unwrap();
        let artifacts: Vec<Artifact> = (0..8)
            .map(|i| {
                let contents = format!("artifact-{i}-contents");
                let rel = format!("com/example/lib{i}.jar");
                let path = root.join(&rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, &contents).unwrap();
                Artifact {
                    path: rel,
                    url: "https://example.invalid/lib.jar".into(),
                    size: contents.len() as u64,
                    sha1: Some(hex(contents.as_bytes())),
                }
            })
            .collect();
        for artifact in &artifacts {
            assert!(runtime_file_verified(&root, artifact));
        }
        // Batched: the whole pass staged markers without touching the disk.
        assert!(!runtime_cache_path(&root).exists());
        flush_runtime_caches();
        let path = runtime_cache_path(&root);
        let cache: RuntimeVerifiedCache =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(cache.files.len(), artifacts.len());
        assert!(cache.files.values().all(|entry| entry.ok));
        // A repeat pass is served from the markers: flushing again rewrites nothing.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        let pinned = file_identity(&path).unwrap();
        for artifact in &artifacts {
            assert!(runtime_file_verified(&root, artifact));
        }
        flush_runtime_caches();
        assert_eq!(file_identity(&path).unwrap(), pinned);
    }

    #[test]
    fn corrupt_cache_falls_back_to_rehashing() {
        let _cache = RUNTIME_CACHE_LOCK.blocking_lock();
        use sha1::Digest as _;
        let hex = |bytes: &[u8]| crate::download::hex_digest(&sha1::Sha1::digest(bytes));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("libraries");
        std::fs::create_dir_all(&root).unwrap();
        let artifact = Artifact {
            path: "com/example/lib.jar".into(),
            url: "https://example.invalid/lib.jar".into(),
            size: 7,
            sha1: Some(hex(b"correct")),
        };
        let path = root.join(&artifact.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"correct").unwrap();
        // A torn write from a crashed older run: garbage reads as empty, never as an error.
        std::fs::write(runtime_cache_path(&root), b"{truncated").unwrap();
        assert!(runtime_file_verified(&root, &artifact));
        std::fs::write(&path, b"corrupt").unwrap();
        touch_mtime(&path);
        assert!(!runtime_file_verified(&root, &artifact));
        flush_runtime_caches();
        // The flush healed the cache file: valid JSON again.
        let cache: RuntimeVerifiedCache =
            serde_json::from_slice(&std::fs::read(runtime_cache_path(&root)).unwrap()).unwrap();
        assert_eq!(cache.files.len(), 1);
    }

    #[test]
    fn extract_native_libraries_skips_unchanged_and_recovers_missing_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let game_dir = dir.path();
        let jar_rel = "org/lwjgl/lwjgl-natives/1.0/lwjgl-natives-1.0.jar";
        let jar_path = game_dir.join("libraries").join(jar_rel);
        std::fs::create_dir_all(jar_path.parent().unwrap()).unwrap();
        {
            let file = std::fs::File::create(&jar_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("liblwjgl.so", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"native-binary-payload").unwrap();
            zip.finish().unwrap();
        }
        let native = Artifact {
            path: jar_rel.to_string(),
            url: "https://example.invalid/lwjgl.jar".into(),
            size: std::fs::metadata(&jar_path).unwrap().len(),
            sha1: Some("0123456789abcdef0123456789abcdef01234567".into()),
        };

        extract_native_libraries(game_dir, "1.21.1", std::slice::from_ref(&native)).unwrap();
        let extracted = natives_dir(game_dir, "1.21.1").join("liblwjgl.so");
        assert_eq!(std::fs::read(&extracted).unwrap(), b"native-binary-payload");

        // Pin a distinct past mtime; a repeat call with matching fingerprint must skip extraction.
        touch_mtime(&extracted);
        let pinned = file_identity(&extracted).unwrap();
        extract_native_libraries(game_dir, "1.21.1", std::slice::from_ref(&native)).unwrap();
        assert_eq!(file_identity(&extracted).unwrap(), pinned);

        // Removing the extracted native forces re-extraction.
        std::fs::remove_file(&extracted).unwrap();
        extract_native_libraries(game_dir, "1.21.1", std::slice::from_ref(&native)).unwrap();
        assert_eq!(std::fs::read(&extracted).unwrap(), b"native-binary-payload");
    }

    #[test]
    fn runtime_plan_matches_checks_game_dir_version_and_loader() {
        let dir = tempfile::tempdir().unwrap();
        let other_dir = tempfile::tempdir().unwrap();
        let plan = RuntimeDownloadPlan {
            game_dir: dir.path().to_path_buf(),
            minecraft_version: "1.21.1".to_string(),
            loader_version_id: Some("fabric-loader-0.19.3-1.21.1".to_string()),
            vanilla_json: Value::Null,
            loader_json: None,
            missing_client: Vec::new(),
            missing_libraries: Vec::new(),
            missing_natives: Vec::new(),
            missing_assets: Vec::new(),
            all_natives: Vec::new(),
            total_libraries_count: 0,
            total_bytes: 0,
        };
        assert!(plan.matches(dir.path(), "1.21.1", Some("fabric-loader-0.19.3-1.21.1")));
        assert!(!plan.matches(
            other_dir.path(),
            "1.21.1",
            Some("fabric-loader-0.19.3-1.21.1")
        ));
        assert!(!plan.matches(dir.path(), "1.21.4", Some("fabric-loader-0.19.3-1.21.1")));
        assert!(!plan.matches(dir.path(), "1.21.1", Some("fabric-loader-0.18.0-1.21.1")));
        assert!(!plan.matches(dir.path(), "1.21.1", None));
    }

    #[test]
    fn local_manifests_ready_requires_valid_version_loader_and_asset_index() {
        let dir = tempfile::tempdir().unwrap();
        let game_dir = dir.path();
        let loader_id = "fabric-loader-0.19.3-1.21.1";

        assert!(!local_manifests_ready(game_dir, "1.21.1", Some(loader_id)));

        let vanilla_path = version_json_path(game_dir, "1.21.1");
        std::fs::create_dir_all(vanilla_path.parent().unwrap()).unwrap();
        std::fs::write(&vanilla_path, r#"{"id":"1.21.1","assetIndex":{"id":"17"}}"#).unwrap();
        // Still missing asset index and loader profile.
        assert!(!local_manifests_ready(game_dir, "1.21.1", None));
        assert!(!local_manifests_ready(game_dir, "1.21.1", Some(loader_id)));

        let asset_index = game_dir.join("assets").join("indexes").join("17.json");
        std::fs::create_dir_all(asset_index.parent().unwrap()).unwrap();
        std::fs::write(&asset_index, r#"{"objects":{}}"#).unwrap();
        assert!(local_manifests_ready(game_dir, "1.21.1", None));
        assert!(!local_manifests_ready(game_dir, "1.21.1", Some(loader_id)));

        // Corrupt loader profile must be rejected; valid one makes it ready.
        let loader_path = version_json_path(game_dir, loader_id);
        std::fs::create_dir_all(loader_path.parent().unwrap()).unwrap();
        std::fs::write(&loader_path, b"{corrupt").unwrap();
        assert!(!local_manifests_ready(game_dir, "1.21.1", Some(loader_id)));

        std::fs::write(
            &loader_path,
            r#"{"id":"fabric-loader-0.19.3-1.21.1","mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient","libraries":[]}"#,
        )
        .unwrap();
        assert!(local_manifests_ready(game_dir, "1.21.1", Some(loader_id)));
    }

    #[test]
    fn inject_drasl_property_adds_non_default_https_mirror_before_main_class() {
        let mut args = vec![
            "-Xmx4096M".into(),
            "-Xms512M".into(),
            "net.fabricmc.loader.impl.launch.knot.KnotClient".into(),
        ];
        inject_drasl_property(&mut args, Some("https://skins.blockfield.pro"));
        assert_eq!(args.len(), 3);

        inject_drasl_property(&mut args, Some("http://skins-ru.blockfield.pro"));
        assert_eq!(args.len(), 3);

        inject_drasl_property(&mut args, Some("https://skins-ru.blockfield.pro/"));
        assert_eq!(
            args,
            vec![
                "-Xmx4096M",
                "-Xms512M",
                "-Dblockfield.drasl=https://skins-ru.blockfield.pro",
                "net.fabricmc.loader.impl.launch.knot.KnotClient",
            ]
        );
    }
}
