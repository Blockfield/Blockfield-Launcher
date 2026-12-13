//! Additive flat `pack-manifest.json` loader with seamless fallback to legacy
//! `index.toml` + `mods/*.pw.toml`, plus `mirrors.json` parsing and multi-mirror probing.

use crate::chunk_delta::{parse_chunk_index, FileChunkSpec};
use crate::download::Downloader;
use crate::installed_files::valid_relative;
use futures_util::StreamExt;
use serde::Deserialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const PACK_MANIFEST_SCHEMA: u32 = 1;
pub const PACK_MANIFEST_FILE: &str = "pack-manifest.json";
pub const MIRRORS_FILE: &str = "mirrors.json";

/// Short range probe (256 KiB) used only when `mirrors.json` advertises >1 mirror.
const MIRROR_PROBE_BYTES: u64 = 256 * 1024;
const MIRROR_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackManifest {
    pub schema: u32,
    pub version: String,
    pub index_hash: String,
    pub minecraft: String,
    #[serde(default)]
    pub loader: Option<String>,
    #[serde(default)]
    pub small_bundle: Option<SmallBundleMeta>,
    #[serde(default)]
    pub chunk_index: Option<ChunkIndexMeta>,
    pub files: Vec<PackManifestFile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmallBundleMeta {
    pub format: String,
    pub sha256: String,
    pub size: u64,
    pub r2_key: String,
    pub fallback_path: String,
    #[serde(default)]
    pub file_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkIndexMeta {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub r2_key: String,
    pub hash_format: String,
    pub hash: String,
    pub fallback_path: String,
    #[serde(default = "default_side")]
    pub side: String,
    #[serde(default)]
    pub preserve: bool,
    #[serde(default)]
    pub in_small_bundle: bool,
    #[serde(default)]
    pub chunked: bool,
}

fn default_side() -> String {
    "both".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct MirrorsConfig {
    pub schema: u32,
    #[serde(default)]
    pub probe: Option<MirrorProbeSpec>,
    #[serde(default)]
    pub mirrors: Vec<MirrorSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MirrorProbeSpec {
    #[serde(default)]
    pub path: String,
    pub hash: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MirrorSpec {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct ResolvedMirror {
    pub name: String,
    /// Template containing `{hash}`, e.g. `"https://r2.blockfield.pro/{hash}"`.
    pub url_template: String,
    /// Measured throughput in MB/s when probed (only when >1 mirror existed).
    pub speed_mb_s: Option<String>,
}

impl ResolvedMirror {
    pub fn resolve_url(&self, r2_key: &str) -> Option<String> {
        if r2_key.is_empty() || !self.url_template.contains("{hash}") {
            return None;
        }
        Some(self.url_template.replace("{hash}", r2_key))
    }
}

/// Strip `pack.toml` from a resolved pack URL to get its base directory URL (without trailing `/`).
pub fn pack_base_dir_url(pack_url: &str) -> String {
    let trimmed = pack_url.trim().trim_end_matches('/');
    if let Some(dir) = trimmed.strip_suffix("/pack.toml") {
        dir.to_string()
    } else if let Some((dir, _)) = trimmed.rsplit_once('/') {
        dir.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Join a base URL with a relative POSIX path, percent-encoding path segments cleanly.
pub fn join_pack_url(base_dir: &str, relative: &str) -> Result<String, String> {
    let base = base_dir.trim_end_matches('/');
    let mut url = url::Url::parse(&format!("{base}/"))
        .map_err(|e| format!("Invalid pack base URL {base}: {e}"))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|()| format!("Cannot build path on URL {base}"))?;
        segs.pop_if_empty();
        for part in relative.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err(format!("Unsafe relative URL path: {relative}"));
            }
            segs.push(part);
        }
    }
    Ok(url.into())
}

fn validate_manifest(manifest: &PackManifest) -> Result<(), String> {
    if manifest.schema != PACK_MANIFEST_SCHEMA {
        return Err(format!(
            "Unsupported pack-manifest schema: {}",
            manifest.schema
        ));
    }
    if manifest.index_hash.is_empty() || manifest.minecraft.is_empty() {
        return Err("pack-manifest.json missing indexHash or minecraft".to_string());
    }
    for entry in &manifest.files {
        if !valid_relative(&entry.path) {
            return Err(format!("Unsafe path in pack-manifest.json: {}", entry.path));
        }
    }
    if let Some(ref bundle) = manifest.small_bundle {
        if !valid_relative(&bundle.fallback_path) {
            return Err(format!(
                "Unsafe smallBundle fallbackPath: {}",
                bundle.fallback_path
            ));
        }
    }
    if let Some(ref idx) = manifest.chunk_index {
        if !valid_relative(&idx.path) {
            return Err(format!("Unsafe chunkIndex path: {}", idx.path));
        }
    }
    Ok(())
}

/// Fetch `pack-manifest.json` (1 HTTP request) and `mirrors.json` concurrently.
/// Automatically falls back to legacy `index.toml` + `.pw.toml` if `pack-manifest.json` is absent (404).
pub async fn fetch_manifest_and_mirrors(
    pack_url: &str,
    expected_version: &str,
    expected_index_hash: &str,
    expected_minecraft: &str,
    expected_loader: Option<&str>,
    client: &reqwest::Client,
) -> Result<(PackManifest, Vec<ResolvedMirror>, String), String> {
    let base_dir = pack_base_dir_url(pack_url);
    let manifest_url = format!("{base_dir}/{PACK_MANIFEST_FILE}");
    let mirrors_url = format!("{base_dir}/{MIRRORS_FILE}");

    let manifest_fut = fetch_optional_text(client, &manifest_url);
    let mirrors_fut = fetch_optional_text(client, &mirrors_url);
    let (manifest_res, mirrors_res) = tokio::join!(manifest_fut, mirrors_fut);

    let mirrors = match mirrors_res {
        Ok(Some(text)) => match serde_json::from_str::<MirrorsConfig>(&text) {
            Ok(cfg) => resolve_mirrors(&cfg, client).await,
            Err(err) => {
                log::warn!("[pack-manifest] ignoring malformed mirrors.json: {err}");
                Vec::new()
            }
        },
        Ok(None) => Vec::new(),
        Err(err) => {
            log::warn!("[pack-manifest] mirrors.json fetch skipped: {err}");
            Vec::new()
        }
    };

    if let Ok(Some(text)) = manifest_res {
        match serde_json::from_str::<PackManifest>(&text) {
            Ok(manifest) => {
                if let Err(err) = validate_manifest(&manifest) {
                    log::warn!("[pack-manifest] invalid pack-manifest.json, falling back: {err}");
                } else if !expected_index_hash.is_empty()
                    && manifest.index_hash != expected_index_hash
                {
                    log::warn!(
                        "[pack-manifest] indexHash drift ({} != {}), falling back to index.toml",
                        manifest.index_hash,
                        expected_index_hash
                    );
                } else {
                    return Ok((manifest, mirrors, base_dir));
                }
            }
            Err(err) => {
                log::warn!("[pack-manifest] parse error, falling back to index.toml: {err}");
            }
        }
    }

    // Backwards-compatible fallback: synthesize PackManifest from index.toml + mods/*.pw.toml.
    let manifest = load_legacy_packwiz_manifest(
        &base_dir,
        expected_version,
        expected_index_hash,
        expected_minecraft,
        expected_loader,
        client,
    )
    .await?;
    Ok((manifest, mirrors, base_dir))
}

async fn fetch_optional_text(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<String>, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("{url}: {e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let resp = resp.error_for_status().map_err(|e| format!("{url}: {e}"))?;
    let text = resp.text().await.map_err(|e| format!("{url}: {e}"))?;
    Ok(Some(text))
}

/// Rank mirrors from `mirrors.json`. When only 1 mirror exists (e.g. Cloudflare R2), use it
/// immediately without spending a probe request; when >1 mirror exists, probe 256 KiB in parallel.
async fn resolve_mirrors(cfg: &MirrorsConfig, client: &reqwest::Client) -> Vec<ResolvedMirror> {
    let valid: Vec<MirrorSpec> = cfg
        .mirrors
        .iter()
        .filter(|m| {
            !m.name.trim().is_empty()
                && m.url.contains("{hash}")
                && (m.url.starts_with("https://")
                    || (cfg!(debug_assertions) && m.url.starts_with("http://")))
        })
        .cloned()
        .collect();
    if valid.is_empty() {
        return Vec::new();
    }
    if valid.len() == 1 {
        let m = &valid[0];
        return vec![ResolvedMirror {
            name: m.name.clone(),
            url_template: m.url.clone(),
            speed_mb_s: None,
        }];
    }
    let Some(probe) = cfg.probe.as_ref().filter(|p| !p.hash.is_empty()) else {
        return valid
            .into_iter()
            .map(|m| ResolvedMirror {
                name: m.name,
                url_template: m.url,
                speed_mb_s: None,
            })
            .collect();
    };

    let probe_hash = probe.hash.clone();
    let client = client.clone();
    let probed: Vec<(f64, ResolvedMirror)> = futures_util::stream::iter(valid)
        .map(|m| {
            let probe_url = m.url.replace("{hash}", &probe_hash);
            let name = m.name;
            let template = m.url;
            let client = client.clone();
            async move {
                let start = Instant::now();
                let req = client.get(&probe_url).timeout(MIRROR_PROBE_TIMEOUT).header(
                    reqwest::header::RANGE,
                    format!("bytes=0-{}", MIRROR_PROBE_BYTES - 1),
                );
                let speed = match req.send().await {
                    Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                        Ok(bytes) if !bytes.is_empty() => {
                            let secs = start.elapsed().as_secs_f64().max(0.001);
                            (bytes.len() as f64 / 1_000_000.0) / secs
                        }
                        _ => -1.0,
                    },
                    _ => -1.0,
                };
                let speed_label = (speed >= 0.0).then(|| format!("{speed:.1}"));
                (
                    speed,
                    ResolvedMirror {
                        name,
                        url_template: template,
                        speed_mb_s: speed_label,
                    },
                )
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;

    let mut ranked = probed;
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    ranked
        .into_iter()
        .filter(|(speed, _)| *speed >= 0.0)
        .map(|(_, mirror)| mirror)
        .collect()
}

/// Fetch and verify `pack-chunks.bin` (`BFCH` v1).
pub async fn fetch_chunk_index(
    base_dir: &str,
    meta: &ChunkIndexMeta,
    client: &reqwest::Client,
) -> Result<HashMap<String, FileChunkSpec>, String> {
    let url = join_pack_url(base_dir, &meta.path)?;
    let resp = client
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Failed to fetch {url}: {e}"))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read {url}: {e}"))?;
    use sha2::Digest;
    let actual = crate::download::hex_digest(&sha2::Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(&meta.sha256) {
        return Err(format!(
            "pack-chunks.bin SHA-256 mismatch: expected {}, got {actual}",
            meta.sha256
        ));
    }
    parse_chunk_index(&bytes)
}

// ---------------------------------------------------------------------------
// Legacy packwiz (`index.toml` + `mods/*.pw.toml`) fallback parser
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct IndexEntry {
    file: String,
    hash: String,
    hash_format: Option<String>,
    metafile: bool,
    preserve: bool,
}

/// Strip a TOML `#` comment while preserving `#` inside single- or double-quoted strings.
fn strip_toml_comment(raw: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return raw[..idx].trim(),
                _ => {}
            }
        }
    }
    raw.trim()
}

fn verify_bytes_digest(bytes: &[u8], fmt: &str, expected: &str) -> bool {
    let actual = match fmt.to_ascii_lowercase().as_str() {
        "sha256" => {
            use sha2::Digest;
            crate::download::hex_digest(&sha2::Sha256::digest(bytes))
        }
        "sha512" => {
            use sha2::Digest;
            crate::download::hex_digest(&sha2::Sha512::digest(bytes))
        }
        "sha1" => {
            use sha1::Digest;
            crate::download::hex_digest(&sha1::Sha1::digest(bytes))
        }
        "md5" => {
            use md5::Digest;
            crate::download::hex_digest(&md5::Md5::digest(bytes))
        }
        _ => return false,
    };
    actual.eq_ignore_ascii_case(expected)
}

fn parse_index_toml(text: &str) -> Result<(String, Vec<IndexEntry>), String> {
    let mut default_fmt = "sha256".to_string();
    let mut entries: Vec<IndexEntry> = Vec::new();
    let mut current: Option<IndexEntry> = None;

    for raw in text.lines() {
        let line = strip_toml_comment(raw);
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[")
            && line.ends_with("]]")
            && line[2..line.len() - 2].trim() == "files"
        {
            if let Some(entry) = current.take() {
                if !entry.file.is_empty() {
                    entries.push(entry);
                }
            }
            current = Some(IndexEntry::default());
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = unquote_toml_string(val.trim());
        match current.as_mut() {
            None => {
                if key == "hash-format" {
                    default_fmt = val;
                }
            }
            Some(entry) => match key {
                "file" => entry.file = val,
                "hash" => entry.hash = val,
                "hash-format" => entry.hash_format = Some(val),
                "metafile" => entry.metafile = val == "true",
                "preserve" => entry.preserve = val == "true",
                _ => {}
            },
        }
    }
    if let Some(entry) = current {
        if !entry.file.is_empty() {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return Err("Malformed or empty legacy index.toml".to_string());
    }
    Ok((default_fmt, entries))
}

#[derive(Debug, Default)]
struct PwMetafile {
    filename: String,
    side: String,
    url: String,
    hash_format: String,
    hash: String,
}

fn parse_pw_toml(text: &str) -> Result<PwMetafile, String> {
    let mut section = String::new();
    let mut meta = PwMetafile {
        side: "both".to_string(),
        ..Default::default()
    };
    for raw in text.lines() {
        let line = strip_toml_comment(raw);
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = sec.trim().to_string();
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = unquote_toml_string(val.trim());
        match (section.as_str(), key) {
            ("", "filename") => meta.filename = val,
            ("", "side") => meta.side = val,
            ("download", "url") => meta.url = val,
            ("download", "hash-format") => meta.hash_format = val,
            ("download", "hash") => meta.hash = val,
            _ => {}
        }
    }
    if meta.filename.is_empty() || meta.url.is_empty() || meta.hash.is_empty() {
        return Err("Malformed .pw.toml metafile".to_string());
    }
    if meta.hash_format.is_empty() {
        meta.hash_format = "sha256".to_string();
    }
    Ok(meta)
}

fn unquote_toml_string(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.trim_matches('\'').to_string();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Ok(code) = u32::from_str_radix(&hex, 16) {
                    if let Some(decoded) = char::from_u32(code) {
                        out.push(decoded);
                    }
                }
            }
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

async fn load_legacy_packwiz_manifest(
    base_dir: &str,
    version: &str,
    index_hash: &str,
    minecraft: &str,
    loader: Option<&str>,
    client: &reqwest::Client,
) -> Result<PackManifest, String> {
    let index_url = format!("{base_dir}/index.toml");
    let resp = client
        .get(&index_url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Failed to fetch {index_url}: {e}"))?;
    let index_bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read {index_url}: {e}"))?;
    if !index_hash.is_empty() {
        use sha2::Digest;
        let actual = crate::download::hex_digest(&sha2::Sha256::digest(&index_bytes));
        if !actual.eq_ignore_ascii_case(index_hash) {
            return Err(format!(
                "index.toml SHA-256 mismatch: expected {index_hash}, got {actual}"
            ));
        }
    }
    let index_text = String::from_utf8(index_bytes.to_vec())
        .map_err(|e| format!("Invalid UTF-8 in index.toml: {e}"))?;
    let (default_fmt, entries) = parse_index_toml(&index_text)?;

    let mut files: Vec<PackManifestFile> = Vec::with_capacity(entries.len());
    let mut metafiles: Vec<IndexEntry> = Vec::new();
    for entry in entries {
        if !valid_relative(&entry.file) {
            return Err(format!("Unsafe path in index.toml: {}", entry.file));
        }
        if entry.metafile {
            metafiles.push(entry);
        } else {
            let fmt = entry
                .hash_format
                .unwrap_or_else(|| default_fmt.clone())
                .to_ascii_lowercase();
            let sha256 = if fmt == "sha256" {
                entry.hash.clone()
            } else {
                String::new()
            };
            files.push(PackManifestFile {
                fallback_path: entry.file.clone(),
                path: entry.file,
                size: 0,
                r2_key: entry.hash.clone(),
                sha256,
                hash_format: fmt,
                hash: entry.hash,
                side: "both".to_string(),
                preserve: entry.preserve,
                in_small_bundle: false,
                chunked: false,
            });
        }
    }

    // Fetch all `.pw.toml` metafiles concurrently (16 in flight), verifying each against index.toml.
    let base_owned = base_dir.to_string();
    let default_fmt_owned = default_fmt.clone();
    let resolved_metas: Vec<Result<Option<PackManifestFile>, String>> =
        futures_util::stream::iter(metafiles)
            .map(|entry| {
                let base_owned = base_owned.clone();
                let default_fmt_owned = default_fmt_owned.clone();
                async move {
                    let url = join_pack_url(&base_owned, &entry.file)?;
                    let resp = client
                        .get(&url)
                        .send()
                        .await
                        .and_then(|r| r.error_for_status())
                        .map_err(|e| format!("Failed to fetch {url}: {e}"))?;
                    let raw_bytes = resp
                        .bytes()
                        .await
                        .map_err(|e| format!("Failed to read {url}: {e}"))?;
                    let meta_fmt = entry.hash_format.as_deref().unwrap_or(&default_fmt_owned);
                    if !verify_bytes_digest(&raw_bytes, meta_fmt, &entry.hash) {
                        return Err(format!(
                            "Metafile digest mismatch for {} (expected {meta_fmt}:{})",
                            entry.file, entry.hash
                        ));
                    }
                    let body = String::from_utf8(raw_bytes.to_vec())
                        .map_err(|e| format!("Invalid UTF-8 in {}: {e}", entry.file))?;
                    let pw = parse_pw_toml(&body).map_err(|e| format!("{}: {e}", entry.file))?;
                    if pw.side == "server" {
                        return Ok(None);
                    }
                    let target_path = match entry.file.rsplit_once('/') {
                        Some((parent, _)) => format!("{parent}/{}", pw.filename),
                        None => pw.filename.clone(),
                    };
                    if !valid_relative(&target_path) {
                        return Err(format!("Unsafe metafile target path: {target_path}"));
                    }
                    // Preserve original download URL origin so non-pack-host URLs still resolve.
                    let fallback_path = pw.url.clone();
                    let fmt = pw.hash_format.to_ascii_lowercase();
                    let sha256 = if fmt == "sha256" {
                        pw.hash.clone()
                    } else {
                        String::new()
                    };
                    Ok(Some(PackManifestFile {
                        path: target_path,
                        size: 0,
                        sha256,
                        r2_key: pw.hash.clone(),
                        hash_format: fmt,
                        hash: pw.hash,
                        fallback_path,
                        side: pw.side,
                        preserve: entry.preserve,
                        in_small_bundle: false,
                        chunked: false,
                    }))
                }
            })
            .buffer_unordered(16)
            .collect()
            .await;

    for item in resolved_metas {
        if let Some(file) = item? {
            files.push(file);
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(PackManifest {
        schema: PACK_MANIFEST_SCHEMA,
        version: version.to_string(),
        index_hash: index_hash.to_string(),
        minecraft: minecraft.to_string(),
        loader: loader.map(String::from),
        small_bundle: None,
        chunk_index: None,
        files,
    })
}

/// Build ordered candidate download URLs for a manifest file: mirrors (R2-first) then pack host fallback.
pub fn candidate_urls_for_file(
    entry: &PackManifestFile,
    mirrors: &[ResolvedMirror],
    base_dir: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(mirrors.len() + 1);
    for mirror in mirrors {
        if let Some(url) = mirror.resolve_url(&entry.r2_key) {
            out.push((mirror.name.clone(), url));
        }
    }
    let fallback_url = if entry.fallback_path.starts_with("https://") {
        Ok(entry.fallback_path.clone())
    } else if entry.fallback_path.starts_with("http://") {
        if cfg!(debug_assertions) {
            Ok(entry.fallback_path.clone())
        } else {
            Err(format!(
                "Refused insecure HTTP fallback URL in release build: {}",
                entry.fallback_path
            ))
        }
    } else {
        join_pack_url(base_dir, &entry.fallback_path)
    };
    if let Ok(url) = fallback_url {
        if !out.iter().any(|(_, existing)| existing == &url) {
            let label = crate::download::source_label_for_url(&url)
                .unwrap_or_else(|| "pack host".to_string());
            out.push((label, url));
        }
    }
    out
}

/// Build ordered candidate URLs for `small-files.tar.gz` (R2 content-addressed first, then pack host).
pub fn candidate_urls_for_small_bundle(
    bundle: &SmallBundleMeta,
    mirrors: &[ResolvedMirror],
    base_dir: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(mirrors.len() + 1);
    for mirror in mirrors {
        if let Some(url) = mirror.resolve_url(&bundle.r2_key) {
            out.push((mirror.name.clone(), url));
        }
    }
    if let Ok(url) = join_pack_url(base_dir, &bundle.fallback_path) {
        if !out.iter().any(|(_, existing)| existing == &url) {
            let label = crate::download::source_label_for_url(&url)
                .unwrap_or_else(|| "pack host".to_string());
            out.push((label, url));
        }
    }
    out
}

#[allow(dead_code)]
fn _keep_downloader_import(_: &Downloader) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_base_dir_url_strips_pack_toml() {
        assert_eq!(
            pack_base_dir_url("https://r2.blockfield.pro/pack/v2.85.1/pack.toml"),
            "https://r2.blockfield.pro/pack/v2.85.1"
        );
        assert_eq!(
            pack_base_dir_url("https://blockfield.pro/pack.toml"),
            "https://blockfield.pro"
        );
    }

    #[test]
    fn join_pack_url_encodes_spaces_and_rejects_traversal() {
        assert_eq!(
            join_pack_url("https://blockfield.pro", "files/mods/Elite x Guns.jar").unwrap(),
            "https://blockfield.pro/files/mods/Elite%20x%20Guns.jar"
        );
        assert!(join_pack_url("https://blockfield.pro", "../secret").is_err());
    }

    #[test]
    fn parses_legacy_index_and_pw_toml() {
        let idx = r#"
hash-format = "sha256"

[[files]]
file = "config/user.toml"
hash = "aaa"
preserve = true

[[files]]
file = "mods/bf.pw.toml"
hash = "bbb"
metafile = true
"#;
        let (fmt, entries) = parse_index_toml(idx).unwrap();
        assert_eq!(fmt, "sha256");
        assert_eq!(entries.len(), 2);
        assert!(entries[0].preserve);
        assert!(entries[1].metafile);

        let pw = parse_pw_toml(
            r#"
name = "Blockfield"
filename = "bf-1.0.jar"
side = "client"

[download]
url = "https://blockfield.pro/files/mods/bf-1.0.jar"
hash-format = "sha512"
hash = "deadbeef"
"#,
        )
        .unwrap();
        assert_eq!(pw.filename, "bf-1.0.jar");
        assert_eq!(pw.side, "client");
        assert_eq!(pw.hash_format, "sha512");
        assert_eq!(pw.hash, "deadbeef");
    }

    #[test]
    fn toml_comment_stripper_preserves_hash_inside_quoted_values() {
        let idx = r#"
hash-format = "sha256" # default hash

[[files]]
file = "config/profile#2.toml" # trailing comment
hash = "abc123"
"#;
        let (fmt, entries) = parse_index_toml(idx).unwrap();
        assert_eq!(fmt, "sha256");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file, "config/profile#2.toml");
        assert_eq!(entries[0].hash, "abc123");
    }

    #[test]
    fn candidate_urls_for_file_labels_external_cdn_and_mirrors() {
        let mirrors = vec![ResolvedMirror {
            name: "Cloudflare R2".to_string(),
            url_template: "https://r2.blockfield.pro/{hash}".to_string(),
            speed_mb_s: None,
        }];

        let external = PackManifestFile {
            path: "mods/VanillaBackport.jar".to_string(),
            size: 1024,
            sha256: "abc".to_string(),
            r2_key: String::new(),
            hash_format: "sha512".to_string(),
            hash: "def".to_string(),
            fallback_path: "https://cdn.modrinth.com/data/6xwxDTgf/versions/v1/VanillaBackport.jar"
                .to_string(),
            side: "both".to_string(),
            preserve: false,
            in_small_bundle: false,
            chunked: false,
        };
        assert_eq!(
            candidate_urls_for_file(&external, &mirrors, "https://blockfield.pro"),
            vec![(
                "cdn.modrinth.com".to_string(),
                "https://cdn.modrinth.com/data/6xwxDTgf/versions/v1/VanillaBackport.jar"
                    .to_string(),
            )]
        );

        let mirrored = PackManifestFile {
            path: "mods/blockfield-client.jar".to_string(),
            size: 2048,
            sha256: "111".to_string(),
            r2_key: "r2hash".to_string(),
            hash_format: "sha512".to_string(),
            hash: "r2hash".to_string(),
            fallback_path: "files/mods/blockfield-client.jar".to_string(),
            side: "client".to_string(),
            preserve: false,
            in_small_bundle: false,
            chunked: false,
        };
        assert_eq!(
            candidate_urls_for_file(&mirrored, &mirrors, "https://blockfield.pro"),
            vec![
                (
                    "Cloudflare R2".to_string(),
                    "https://r2.blockfield.pro/r2hash".to_string(),
                ),
                (
                    "blockfield.pro".to_string(),
                    "https://blockfield.pro/files/mods/blockfield-client.jar".to_string(),
                ),
            ]
        );
    }
}
