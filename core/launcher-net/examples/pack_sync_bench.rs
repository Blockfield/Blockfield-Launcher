//! Reproducible 3-scenario download benchmark for `launcher_net::pack_sync`.
//!
//! Runs a local async HTTP server with configurable bandwidth (Mbps) and RTT (ms)
//! and compares:
//!   - `legacy`: packwiz-style `index.toml` + `.pw.toml` + per-file HTTP (no small bundle,
//!     no ZIP-boundary Range delta, no shared CAS)
//!   - `native`: `pack-manifest.json` + `small-files.tar.gz` + `pack-chunks.bin` Range-delta
//!     + 4-stream parallel Range + shared CAS
//!
//! Scenarios:
//!   1. `cold`: fresh install from scratch (500 small `tacz/` files + configs + large mod JARs)
//!   2. `patch`: `blockfield-client` JAR update (90%+ unchanged assets) + 2 config changes
//!   3. `workshop`: Workshop install on top of already-installed Game (CAS deduplication)

use launcher_net::chunk_delta::{chunk_file_bytes, CHUNK_INDEX_MAGIC, CHUNK_INDEX_VERSION};
use launcher_net::download::{hex_digest, noop_guard_sink, Downloader};
use launcher_net::pack_sync::{noop_sync_progress_sink, sync_pack, PackSyncOptions};
use sha2::Digest;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

struct ServerState {
    routes: HashMap<String, Vec<u8>>,
    rtt: Duration,
    bytes_per_sec: f64,
    requests: AtomicUsize,
    bytes_sent: AtomicU64,
    /// Shared token-bucket next-available timestamp so parallel streams share link bandwidth.
    next_slot: Mutex<Instant>,
}

async fn start_throttled_server(
    routes: HashMap<String, Vec<u8>>,
    mbps: f64,
    rtt_ms: u64,
) -> (String, Arc<ServerState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(ServerState {
        routes,
        rtt: Duration::from_millis(rtt_ms),
        bytes_per_sec: (mbps * 1_000_000.0) / 8.0,
        requests: AtomicUsize::new(0),
        bytes_sent: AtomicU64::new(0),
        next_slot: Mutex::new(Instant::now()),
    });
    let state_loop = state.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let st = state_loop.clone();
            tokio::spawn(async move {
                const MAX_HEADER_BYTES: usize = 16 * 1024;
                let mut raw_req = Vec::with_capacity(512);
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw_req.extend_from_slice(&chunk[..n]);
                    if raw_req.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if raw_req.len() >= MAX_HEADER_BYTES {
                        return;
                    }
                }
                if raw_req.is_empty() {
                    return;
                }
                // Simulate 1 RTT per HTTP request.
                if !st.rtt.is_zero() {
                    tokio::time::sleep(st.rtt).await;
                }
                let req = String::from_utf8_lossy(&raw_req);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                st.requests.fetch_add(1, Ordering::SeqCst);
                let range_hdr = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string());

                let Some(body) = st.routes.get(path) else {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                };

                let (header, slice): (String, &[u8]) = if let Some(range) =
                    range_hdr.and_then(|r| r.strip_prefix("bytes=").map(str::to_string))
                {
                    let (s_str, e_str) = range.split_once('-').unwrap_or(("0", ""));
                    let start: usize = s_str.parse().unwrap_or(0);
                    let end: usize = if e_str.is_empty() {
                        body.len().saturating_sub(1)
                    } else {
                        e_str.parse().unwrap_or(body.len().saturating_sub(1))
                    }
                    .min(body.len().saturating_sub(1));
                    let slice = &body[start..=end];
                    (
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            body.len()
                        ),
                        slice,
                    )
                } else {
                    (
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            body.len()
                        ),
                        body.as_slice(),
                    )
                };

                // Pace payload bytes on shared link bandwidth.
                let tx_dur = Duration::from_secs_f64(slice.len() as f64 / st.bytes_per_sec);
                let wait_until = {
                    let mut guard = st.next_slot.lock().await;
                    let now = Instant::now();
                    let start = (*guard).max(now);
                    let end = start + tx_dur;
                    *guard = end;
                    end
                };
                let now = Instant::now();
                if wait_until > now {
                    tokio::time::sleep(wait_until - now).await;
                }
                st.bytes_sent
                    .fetch_add(slice.len() as u64, Ordering::SeqCst);
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(slice).await;
            });
        }
    });
    (format!("http://{addr}"), state)
}

fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
    let mut s = seed;
    (0..len)
        .map(|_| {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as u8
        })
        .collect()
}

fn make_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zf = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in entries {
            zf.start_file(*name, opts).unwrap();
            zf.write_all(bytes).unwrap();
        }
        zf.finish().unwrap();
    }
    buf.into_inner()
}

fn make_tar_gz(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut tar_buf = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_buf);
        for (name, bytes) in entries {
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(bytes.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            builder
                .append_data(&mut hdr, name, bytes.as_slice())
                .unwrap();
        }
        builder.finish().unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_buf).unwrap();
    gz.finish().unwrap()
}

fn encode_chunks(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(CHUNK_INDEX_MAGIC);
    out.extend_from_slice(&CHUNK_INDEX_VERSION.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    for (_, data) in files {
        let chunks = chunk_file_bytes(data);
        out.extend_from_slice(&sha2::Sha256::digest(data));
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        for (_, rec) in chunks {
            out.extend_from_slice(&rec.len.to_le_bytes());
            out.extend_from_slice(&rec.hash16);
        }
    }
    out
}

struct PackFixture {
    routes: HashMap<String, Vec<u8>>,
    v1_index_hash: String,
    v2_index_hash: String,
    pack_total_bytes: u64,
}

fn build_fixture() -> PackFixture {
    // Realistic proportions (scaled 10x down on mod payload bytes so 10 Mbps runs finish quickly,
    // while keeping the exact 500 small tacz/ files so HTTP RTT overhead is 100% realistic!).
    let mut small_v1: Vec<(String, Vec<u8>)> = (0..500)
        .map(|i| {
            (
                format!("tacz/pack/gun_{i:03}.json"),
                format!("{{\"gun\":{i},\"damage\":42,\"recoil\":[0.1,0.2,0.3]}}\n")
                    .repeat(8)
                    .into_bytes(),
            )
        })
        .collect();
    small_v1.push(("config/a.toml".into(), b"setting_a = 1\n".to_vec()));
    small_v1.push(("config/b.toml".into(), b"setting_b = 1\n".to_vec()));

    let mut small_v2 = small_v1.clone();
    small_v2[500].1 = b"setting_a = 2\n".to_vec();
    small_v2[501].1 = b"setting_b = 2\n".to_vec();

    // 4.5 MiB shared texture/sound payload inside blockfield-client + 2 other large mods (~12 MiB total).
    let shared_tex = pseudo_random(1, 4 * 1024 * 1024);
    let shared_ogg = pseudo_random(2, 512 * 1024);
    let bf_v1 = make_jar(&[
        ("assets/blockfield/textures/atlas.png", &shared_tex),
        ("assets/blockfield/sounds/fire.ogg", &shared_ogg),
        ("com/blockfield/Client.class", &pseudo_random(10, 64 * 1024)),
    ]);
    let bf_v2 = make_jar(&[
        ("assets/blockfield/textures/atlas.png", &shared_tex),
        ("assets/blockfield/sounds/fire.ogg", &shared_ogg),
        ("com/blockfield/Client.class", &pseudo_random(20, 64 * 1024)),
    ]);
    let music_jar = make_jar(&[("assets/music/theme.ogg", &pseudo_random(3, 5 * 1024 * 1024))]);
    let tacz_jar = make_jar(&[("assets/tacz/models.bin", &pseudo_random(4, 3 * 1024 * 1024))]);

    let bundle_v1 = make_tar_gz(&small_v1);
    let bundle_v2 = make_tar_gz(&small_v2);
    let chunks_v2 = encode_chunks(&[
        ("mods/blockfield-client-2.85.2.jar".into(), bf_v2.clone()),
        ("mods/blockfield-music-7.jar".into(), music_jar.clone()),
    ]);

    let mut routes = HashMap::new();
    let pack_total_bytes = small_v1.iter().map(|(_, b)| b.len() as u64).sum::<u64>()
        + (bf_v1.len() + music_jar.len() + tacz_jar.len()) as u64;

    let mut add_release = |prefix: &str,
                           version: &str,
                           small: &[(String, Vec<u8>)],
                           bundle: &[u8],
                           bf_name: &str,
                           bf_bytes: &[u8],
                           chunks: Option<&[u8]>|
     -> String {
        let mut index_toml = String::from("hash-format = \"sha256\"\n");
        let mut manifest_files = Vec::new();
        for (path, bytes) in small {
            let sha = hex_digest(&sha2::Sha256::digest(bytes));
            index_toml.push_str(&format!(
                "\n[[files]]\nfile = \"{path}\"\nhash = \"{sha}\"\n"
            ));
            routes.insert(format!("/{prefix}/{path}"), bytes.clone());
            manifest_files.push(serde_json::json!({
                "path": path,
                "size": bytes.len(),
                "sha256": sha,
                "r2Key": sha,
                "hashFormat": "sha256",
                "hash": sha,
                "fallbackPath": path,
                "side": "both",
                "preserve": false,
                "inSmallBundle": true,
                "chunked": false
            }));
        }
        for (pw_name, fname, bytes) in [
            ("mods/blockfield-client.pw.toml", bf_name, bf_bytes),
            (
                "mods/blockfield-music.pw.toml",
                "blockfield-music-7.jar",
                music_jar.as_slice(),
            ),
            ("mods/tacz.pw.toml", "tacz-0.7.0.jar", tacz_jar.as_slice()),
        ] {
            let sha256 = hex_digest(&sha2::Sha256::digest(bytes));
            let sha512 = hex_digest(&sha2::Sha512::digest(bytes));
            let pw = format!(
                "name = \"{fname}\"\nfilename = \"{fname}\"\nside = \"both\"\n\n[download]\nurl = \"files/mods/{fname}\"\nhash-format = \"sha512\"\nhash = \"{sha512}\"\n"
            );
            let pw_sha = hex_digest(&sha2::Sha256::digest(pw.as_bytes()));
            index_toml.push_str(&format!(
                "\n[[files]]\nfile = \"{pw_name}\"\nhash = \"{pw_sha}\"\nmetafile = true\n"
            ));
            routes.insert(format!("/{prefix}/{pw_name}"), pw.into_bytes());
            routes.insert(format!("/{prefix}/files/mods/{fname}"), bytes.to_vec());
            manifest_files.push(serde_json::json!({
                "path": format!("mods/{fname}"),
                "size": bytes.len(),
                "sha256": sha256,
                "r2Key": sha512,
                "hashFormat": "sha512",
                "hash": sha512,
                "fallbackPath": format!("files/mods/{fname}"),
                "side": "both",
                "preserve": false,
                "inSmallBundle": false,
                "chunked": chunks.is_some() && bytes.len() >= 4 * 1024 * 1024
            }));
        }
        let idx_hash = hex_digest(&sha2::Sha256::digest(index_toml.as_bytes()));
        routes.insert(format!("/{prefix}/index.toml"), index_toml.into_bytes());

        // Fast-manifest route (`/native-<prefix>/...`) vs legacy-only route (`/legacy-<prefix>/...`)
        let bundle_sha = hex_digest(&sha2::Sha256::digest(bundle));
        routes.insert(format!("/{prefix}/small-files.tar.gz"), bundle.to_vec());
        let chunk_meta = chunks.map(|c| {
            let cs = hex_digest(&sha2::Sha256::digest(c));
            routes.insert(format!("/{prefix}/pack-chunks.bin"), c.to_vec());
            serde_json::json!({
                "path": "pack-chunks.bin",
                "sha256": cs,
                "size": c.len()
            })
        });
        let manifest_json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": version,
            "indexHash": idx_hash,
            "minecraft": "1.21.1",
            "loader": "0.19.3",
            "smallBundle": {
                "format": "tar.gz",
                "sha256": bundle_sha,
                "size": bundle.len(),
                "r2Key": bundle_sha,
                "fallbackPath": "small-files.tar.gz",
                "fileCount": small.len()
            },
            "chunkIndex": chunk_meta,
            "files": manifest_files
        }))
        .unwrap();
        routes.insert(format!("/{prefix}/pack-manifest.json"), manifest_json);
        idx_hash
    };

    let v1_hash = add_release(
        "v1",
        "2.85.1",
        &small_v1,
        &bundle_v1,
        "blockfield-client-2.85.1.jar",
        &bf_v1,
        None,
    );
    let v2_hash = add_release(
        "v2",
        "2.85.2",
        &small_v2,
        &bundle_v2,
        "blockfield-client-2.85.2.jar",
        &bf_v2,
        Some(&chunks_v2),
    );

    // Clone routes under `/legacy-v1` and `/legacy-v2` WITHOUT `pack-manifest.json`
    // to measure the legacy packwiz per-file path on the exact same server & files.
    let existing: Vec<(String, Vec<u8>)> = routes
        .iter()
        .filter(|(k, _)| !k.ends_with("pack-manifest.json") && !k.ends_with("pack-chunks.bin"))
        .map(|(k, v)| {
            let trimmed = k.strip_prefix('/').unwrap_or(k);
            (format!("/legacy-{trimmed}"), v.clone())
        })
        .collect();
    for (k, v) in existing {
        routes.insert(k, v);
    }

    PackFixture {
        routes,
        v1_index_hash: v1_hash,
        v2_index_hash: v2_hash,
        pack_total_bytes,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let fixture = build_fixture();
    let profiles = [
        (100.0, 20u64, "100 Mbps / 20ms"),
        (10.0, 80u64, "10 Mbps / 80ms"),
    ];

    let mut report = Vec::new();
    for (mbps, rtt_ms, label) in profiles {
        let (base_url, server) = start_throttled_server(fixture.routes.clone(), mbps, rtt_ms).await;
        let downloader = Downloader::new(Arc::new(|_| {}), Arc::new(|_, _| {}), noop_guard_sink());

        let measure = |server: &ServerState| {
            (
                server.requests.swap(0, Ordering::SeqCst),
                server.bytes_sent.swap(0, Ordering::SeqCst),
            )
        };

        // --- LEGACY (no pack-manifest.json, no bundle, no delta, isolated CAS per dir) ---
        let legacy_tmp = tempfile::tempdir().unwrap();
        let leg_game = legacy_tmp.path().join("legacy_game");
        let leg_ws = legacy_tmp.path().join("legacy_ws");
        let leg_app = legacy_tmp.path().join("app");
        std::fs::create_dir_all(&leg_game).unwrap();
        std::fs::create_dir_all(&leg_ws).unwrap();

        // Point CAS to isolated throwaway per run to simulate pre-CAS legacy behavior.
        std::env::set_var("BLOCKFIELD_CAS_DIR", legacy_tmp.path().join("cas_leg_1"));
        measure(&server);
        let t0 = Instant::now();
        sync_pack(PackSyncOptions {
            game_dir: &leg_game,
            app_data_dir: &leg_app,
            pack_url: &format!("{base_url}/legacy-v1/pack.toml"),
            expected_version: "2.85.1",
            expected_index_hash: &fixture.v1_index_hash,
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        let leg_cold_ms = t0.elapsed().as_millis();
        let (leg_cold_reqs, leg_cold_bytes) = measure(&server);

        std::env::set_var("BLOCKFIELD_CAS_DIR", legacy_tmp.path().join("cas_leg_2"));
        let t0 = Instant::now();
        sync_pack(PackSyncOptions {
            game_dir: &leg_game,
            app_data_dir: &leg_app,
            pack_url: &format!("{base_url}/legacy-v2/pack.toml"),
            expected_version: "2.85.2",
            expected_index_hash: &fixture.v2_index_hash,
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        let leg_patch_ms = t0.elapsed().as_millis();
        let (leg_patch_reqs, leg_patch_bytes) = measure(&server);

        std::env::set_var("BLOCKFIELD_CAS_DIR", legacy_tmp.path().join("cas_leg_3"));
        let t0 = Instant::now();
        sync_pack(PackSyncOptions {
            game_dir: &leg_ws,
            app_data_dir: &leg_app,
            pack_url: &format!("{base_url}/legacy-v2/pack.toml"),
            expected_version: "2.85.2",
            expected_index_hash: &fixture.v2_index_hash,
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        let leg_ws_ms = t0.elapsed().as_millis();
        let (leg_ws_reqs, leg_ws_bytes) = measure(&server);

        // --- NATIVE (pack-manifest.json + small-files.tar.gz + Range delta + shared CAS) ---
        let native_tmp = tempfile::tempdir().unwrap();
        let nat_game = native_tmp.path().join("BlockField");
        let nat_ws = native_tmp.path().join("BlockField-Workshop");
        let nat_app = native_tmp.path().join("app");
        std::fs::create_dir_all(&nat_game).unwrap();
        std::fs::create_dir_all(&nat_ws).unwrap();
        std::env::set_var(
            "BLOCKFIELD_CAS_DIR",
            native_tmp.path().join("BlockField-Cache"),
        );

        measure(&server);
        let t0 = Instant::now();
        let r_cold = sync_pack(PackSyncOptions {
            game_dir: &nat_game,
            app_data_dir: &nat_app,
            pack_url: &format!("{base_url}/v1/pack.toml"),
            expected_version: "2.85.1",
            expected_index_hash: &fixture.v1_index_hash,
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        let nat_cold_ms = t0.elapsed().as_millis();
        let (nat_cold_reqs, nat_cold_bytes) = measure(&server);

        let t0 = Instant::now();
        let r_patch = sync_pack(PackSyncOptions {
            game_dir: &nat_game,
            app_data_dir: &nat_app,
            pack_url: &format!("{base_url}/v2/pack.toml"),
            expected_version: "2.85.2",
            expected_index_hash: &fixture.v2_index_hash,
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        let nat_patch_ms = t0.elapsed().as_millis();
        let (nat_patch_reqs, nat_patch_bytes) = measure(&server);

        let t0 = Instant::now();
        let r_ws = sync_pack(PackSyncOptions {
            game_dir: &nat_ws,
            app_data_dir: &nat_app,
            pack_url: &format!("{base_url}/v2/pack.toml"),
            expected_version: "2.85.2",
            expected_index_hash: &fixture.v2_index_hash,
            expected_minecraft: "1.21.1",
            expected_loader: Some("0.19.3"),
            downloader: &downloader,
            on_mirror: Arc::new(|_, _| {}),
            on_status: Arc::new(|_, _, _| {}),
            on_progress: noop_sync_progress_sink(),
            force_verify: false,
            total_hold: None,
        })
        .await
        .unwrap();
        let nat_ws_ms = t0.elapsed().as_millis();
        let (nat_ws_reqs, nat_ws_bytes) = measure(&server);

        report.push(serde_json::json!({
            "profile": label,
            "packBytes": fixture.pack_total_bytes,
            "cold": {
                "legacy": { "ms": leg_cold_ms, "requests": leg_cold_reqs, "wireBytes": leg_cold_bytes },
                "native": { "ms": nat_cold_ms, "requests": nat_cold_reqs, "wireBytes": nat_cold_bytes, "smallBundle": r_cold.used_small_bundle }
            },
            "patch": {
                "legacy": { "ms": leg_patch_ms, "requests": leg_patch_reqs, "wireBytes": leg_patch_bytes },
                "native": { "ms": nat_patch_ms, "requests": nat_patch_reqs, "wireBytes": nat_patch_bytes, "deltaFiles": r_patch.delta_files, "deltaSavedBytes": r_patch.bytes_saved_by_delta }
            },
            "workshopOnGame": {
                "legacy": { "ms": leg_ws_ms, "requests": leg_ws_reqs, "wireBytes": leg_ws_bytes },
                "native": { "ms": nat_ws_ms, "requests": nat_ws_reqs, "wireBytes": nat_ws_bytes, "casHits": r_ws.cas_hits, "casSavedBytes": r_ws.bytes_saved_by_cas }
            }
        }));
    }
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}
