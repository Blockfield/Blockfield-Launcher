use futures_util::StreamExt;
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Progress events; the shell emits each payload as `download://progress`.
pub type ProgressSink = Arc<dyn Fn(DownloadProgressPayload) + Send + Sync>;
/// Retry notices as `(file_path, next_attempt_1based)`; the shell emits each
/// as today's exact `launcher://status` retry line.
pub type RetrySink = Arc<dyn Fn(String, u64) + Send + Sync>;
/// Completes one guarded file write (shell's installed-files ownership hook).
pub type WriteFinish = Box<dyn FnOnce() + Send>;
/// Creates the guard for a destination path; core tests use [`noop_guard_sink`].
pub type GuardSink = Arc<dyn Fn(&Path) -> WriteFinish + Send + Sync>;

/// No-op [`GuardSink`] for contexts without installed-files tracking.
pub fn noop_guard_sink() -> GuardSink {
    Arc::new(|_| Box::new(|| {}))
}

/// Serializable progress payload emitted to the frontend via `download://progress`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgressPayload {
    pub unit: ProgressUnit,
    pub file_path: String,
    pub file_index: usize,
    pub file_count: usize,
    pub bytes_downloaded: u64,
    pub file_bytes_total: u64,
    pub total_bytes_downloaded: u64,
    pub total_bytes_all: u64,
    pub speed_bytes_per_sec: u64,
    /// Bytes actually received over the network in this operation, without resumed
    /// partials and cache hits; the only honest base for a transfer speed.
    #[serde(default)]
    pub network_bytes: u64,
    /// False while some phase is still planning or a file size is unknown, so
    /// `total_bytes_all` is still going to grow.
    #[serde(default)]
    pub total_known: bool,
    /// Active CDN / mirror label serving this file (e.g. `"Cloudflare R2"`,
    /// `"cdn.modrinth.com"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Extract a concise host label for a download URL (e.g. `"cdn.modrinth.com"`,
/// `"github.com"`).
pub fn source_label_for_url(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .map(|host| host.trim().to_string())
        .filter(|host| !host.is_empty())
}

fn range_key(file_path: &str, start: u64, end_inclusive: u64) -> PathBuf {
    PathBuf::from(format!("{file_path}#{start}-{end_inclusive}"))
}

fn resolve_source_label(explicit: Option<&str>, url: &str) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| source_label_for_url(url))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProgressUnit {
    Bytes,
    Files,
}

impl DownloadProgressPayload {
    pub fn files(file_path: String, done: usize, total: usize) -> Self {
        Self {
            unit: ProgressUnit::Files,
            file_path,
            file_index: done,
            file_count: total,
            bytes_downloaded: 0,
            file_bytes_total: 0,
            total_bytes_downloaded: 0,
            total_bytes_all: 0,
            speed_bytes_per_sec: 0,
            network_bytes: 0,
            total_known: true,
            source: None,
        }
    }
}

// ponytail: fixed small fan-out; make it configurable only if the mirror starts rate-limiting.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

impl From<DownloadError> for String {
    fn from(e: DownloadError) -> Self {
        e.to_string()
    }
}

/// Global concurrent HTTP transfer cap across Java, Modpack, and Minecraft runtime.
pub const GLOBAL_MAX_CONCURRENCY: usize = 24;
/// Progress emission throttle window in milliseconds.
pub const PROGRESS_EMIT_INTERVAL_MS: u64 = 40;

/// Keeps the operation's total marked as unknown until a phase has planned its downloads.
#[must_use]
pub struct TotalHold(Arc<AtomicUsize>);

impl Drop for TotalHold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Volumes of files whose manifest carries no size, keyed by destination.
#[derive(Default)]
struct DiscoveredSizes {
    counted: HashMap<PathBuf, u64>,
    unknown: HashSet<PathBuf>,
}

/// Streaming download engine with progress callbacks (no Tauri dependency).
pub struct Downloader {
    client: Client,
    progress_sink: ProgressSink,
    retry_sink: RetrySink,
    guard_sink: GuardSink,
    /// Atomic cancel flag — set from any thread without locking the downloader.
    pub cancel_flag: Arc<AtomicBool>,
    /// Shared concurrency cap across all active download phases.
    net_semaphore: Arc<tokio::sync::Semaphore>,
    /// Grand total of bytes across all download phases (set before downloads begin).
    grand_total: AtomicU64,
    /// Cumulative bytes downloaded across all phases (never resets mid-operation).
    cumulative_downloaded: AtomicU64,
    /// High-water credited bytes per partial path in the current operation so mirror
    /// failover or range restarts never double-count already-retained bytes.
    credited_partials: Mutex<HashMap<PathBuf, u64>>,
    /// Bytes received over the network, counting repeated transfers.
    network_bytes: AtomicU64,
    planning_phases: Arc<AtomicUsize>,
    discovered_sizes: Mutex<DiscoveredSizes>,
    /// Progress events are throttled: thousands of small asset chunks per second would
    /// flood the webview IPC and dominate download time.
    last_emit_ms: AtomicU64,
    epoch: Instant,
}

/// Digests computed inline while streaming a download to disk.
#[derive(Debug, Default, Clone)]
pub struct DownloadDigests {
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    pub sha512: Option<String>,
}

const STREAM_BUF_LEN: usize = 64 * 1024;

impl Downloader {
    /// Fast-failover client for a source that has a fallback behind it: 3s
    /// connect / 5s idle-read so a blackholed pack host fails over instead of
    /// stalling the whole install. No per-try total cap here (the caller uses
    /// a single attempt); the normal client still owns total budgets.
    fn fast_client() -> &'static Client {
        static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
        CLIENT.get_or_init(|| {
            Client::builder()
                .connect_timeout(std::time::Duration::from_secs(3))
                .read_timeout(std::time::Duration::from_secs(5))
                .pool_max_idle_per_host(32)
                .tcp_nodelay(true)
                .build()
                .expect("valid HTTP client")
        })
    }

    pub fn new(progress_sink: ProgressSink, retry_sink: RetrySink, guard_sink: GuardSink) -> Self {
        let client_builder = || {
            Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .read_timeout(std::time::Duration::from_secs(30))
                .timeout(std::time::Duration::from_secs(30 * 60))
                .pool_max_idle_per_host(32)
                .tcp_nodelay(true)
        };
        Self {
            client: client_builder().build().expect("valid HTTP client"),
            progress_sink,
            retry_sink,
            guard_sink,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            net_semaphore: Arc::new(tokio::sync::Semaphore::new(GLOBAL_MAX_CONCURRENCY)),
            grand_total: AtomicU64::new(0),
            cumulative_downloaded: AtomicU64::new(0),
            credited_partials: Mutex::new(HashMap::new()),
            network_bytes: AtomicU64::new(0),
            planning_phases: Arc::new(AtomicUsize::new(0)),
            discovered_sizes: Mutex::new(DiscoveredSizes::default()),
            last_emit_ms: AtomicU64::new(u64::MAX),
            epoch: Instant::now(),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn fast_http_client() -> &'static Client {
        Self::fast_client()
    }

    /// Signal the downloader to cancel the current operation.
    /// Non-async: uses atomic flag so it works even when a download is in progress.
    #[allow(dead_code)]
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        log::info!("Download cancel requested");
    }

    /// Reset the cancel flag and cumulative counters before starting a new download.
    pub fn reset_cancel(&self) {
        self.cancel_flag.store(false, Ordering::SeqCst);
        self.cumulative_downloaded.store(0, Ordering::SeqCst);
        self.grand_total.store(0, Ordering::SeqCst);
        self.network_bytes.store(0, Ordering::SeqCst);
        *self.sizes() = DiscoveredSizes::default();
        self.last_emit_ms.store(u64::MAX, Ordering::Relaxed);
        self.credited_partials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Current total expected network bytes across all parallel phases.
    pub fn grand_total(&self) -> u64 {
        self.grand_total.load(Ordering::Relaxed)
    }

    /// Current cumulative network bytes downloaded across all parallel phases.
    pub fn cumulative_downloaded(&self) -> u64 {
        self.cumulative_downloaded.load(Ordering::Relaxed)
    }

    /// True once all expected network bytes have been transferred (or when none were scheduled).
    pub fn is_network_done(&self) -> bool {
        let grand = self.grand_total.load(Ordering::Relaxed);
        self.total_known()
            && (grand == 0 || self.cumulative_downloaded.load(Ordering::Relaxed) >= grand)
    }

    /// Mark the total as incomplete until the returned hold drops, after the phase
    /// has added its planned volume.
    pub fn hold_total(&self) -> TotalHold {
        self.planning_phases.fetch_add(1, Ordering::SeqCst);
        TotalHold(self.planning_phases.clone())
    }

    /// True once every phase is planned and every file size is known.
    pub fn total_known(&self) -> bool {
        self.planning_phases.load(Ordering::SeqCst) == 0 && self.sizes().unknown.is_empty()
    }

    fn sizes(&self) -> std::sync::MutexGuard<'_, DiscoveredSizes> {
        self.discovered_sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn credits(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, u64>> {
        self.credited_partials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Announce downloads whose size the manifest does not state.
    pub fn expect_unknown_sizes(&self, destinations: impl IntoIterator<Item = PathBuf>) {
        self.sizes().unknown.extend(destinations);
    }

    /// Learn the size of an announced download ahead of its transfer. The size the
    /// transfer itself reports wins.
    pub fn announce_size(&self, dest: &Path, size: u64) {
        let mut sizes = self.sizes();
        if sizes.unknown.contains(dest) {
            self.count_size(&mut sizes, dest, size, true);
        }
    }

    /// Count a file of undeclared size exactly once, however many sources and
    /// attempts it takes.
    fn count_discovered_size(&self, dest: &Path, size: u64, is_final: bool) {
        self.count_size(&mut self.sizes(), dest, size, is_final);
    }

    fn count_size(&self, sizes: &mut DiscoveredSizes, dest: &Path, size: u64, is_final: bool) {
        let previous = sizes.counted.get(dest).copied().unwrap_or(0);
        if size > previous {
            self.grand_total
                .fetch_add(size - previous, Ordering::SeqCst);
        } else if is_final {
            self.shrink_grand_total(previous - size);
        }
        if is_final || size > previous {
            sizes.counted.insert(dest.to_path_buf(), size);
        }
        if is_final {
            sizes.unknown.remove(dest);
        }
    }

    fn shrink_grand_total(&self, delta: u64) {
        let current = self.grand_total.load(Ordering::SeqCst);
        self.grand_total
            .fetch_sub(delta.min(current), Ordering::SeqCst);
    }

    /// Give up on a planned transfer of `planned` bytes: only the part already
    /// downloaded to `dest` stays in the total.
    pub fn abandon_planned(&self, dest: &Path, planned: u64) {
        let received = self.credits().get(dest).copied().unwrap_or(0);
        self.shrink_grand_total(planned.saturating_sub(received));
    }

    /// Replace a planned set of ranges with a full download of the same file, keeping
    /// the bytes already received as credit for the full transfer.
    pub fn replace_ranges_with_full(
        &self,
        dest: &Path,
        file_path: &str,
        ranges: &[(u64, u64)],
        full_size: u64,
    ) {
        let planned: u64 = ranges.iter().map(|(start, end)| end - start + 1).sum();
        let keys: Vec<PathBuf> = ranges
            .iter()
            .map(|(start, end)| range_key(file_path, *start, *end))
            .collect();
        self.move_credits(&keys, dest);
        self.add_grand_total(full_size);
        self.shrink_grand_total(planned);
    }

    fn move_credits(&self, from: &[PathBuf], dest: &Path) {
        let mut credits = self.credits();
        let moved: u64 = from.iter().filter_map(|key| credits.remove(key)).sum();
        if moved > 0 {
            let entry = credits.entry(dest.to_path_buf()).or_insert(0);
            *entry = (*entry).max(moved);
        }
    }

    fn record_network_bytes(&self, count: usize) {
        self.network_bytes
            .fetch_add(count as u64, Ordering::Relaxed);
    }

    /// Add `delta` expected bytes from a parallel phase (Java / Modpack / MC runtime)
    /// into the shared byte-progress bar.
    pub fn add_grand_total(&self, delta: u64) {
        if delta > 0 {
            self.grand_total.fetch_add(delta, Ordering::SeqCst);
        }
    }

    /// Emit a byte-progress tick after advancing `cumulative_downloaded`.
    pub fn record_progress_bytes(
        &self,
        delta: u64,
        file_path: &str,
        file_index: usize,
        file_count: usize,
        file_bytes: u64,
        file_total: u64,
    ) {
        self.record_progress_bytes_from_source(
            delta, file_path, file_index, file_count, file_bytes, file_total, None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_progress_bytes_from_source(
        &self,
        delta: u64,
        file_path: &str,
        file_index: usize,
        file_count: usize,
        file_bytes: u64,
        file_total: u64,
        source: Option<&str>,
    ) {
        let cumulative = self
            .cumulative_downloaded
            .fetch_add(delta, Ordering::Relaxed)
            + delta;
        let (grand, raised) = self.sync_grand_total(cumulative);
        if self.should_emit(cumulative, grand, !raised) {
            self.emit_progress(
                file_path, file_index, file_count, file_bytes, file_total, cumulative, grand, 0,
                source,
            );
        }
    }

    /// Ensure `grand_total` never lags behind `cumulative_downloaded` once a byte total is active,
    /// so UI never shows `downloaded > total` (e.g. when a server omits `Content-Length`).
    /// Returns `(grand, raised)` where `raised` is true when `cumulative` overshot the prior total.
    fn sync_grand_total(&self, cumulative: u64) -> (u64, bool) {
        let grand = self.grand_total.load(Ordering::Relaxed);
        if grand > 0 && cumulative > grand {
            let synced = self
                .grand_total
                .fetch_max(cumulative, Ordering::Relaxed)
                .max(cumulative);
            (synced, true)
        } else {
            (grand, false)
        }
    }

    /// True on the first tick, at most once per `PROGRESS_EMIT_INTERVAL_MS`, or on known-total completion.
    fn should_emit(&self, cumulative: u64, grand: u64, allow_completion_bypass: bool) -> bool {
        if allow_completion_bypass && grand > 0 && cumulative >= grand && self.total_known() {
            return true;
        }
        let now = self.epoch.elapsed().as_millis() as u64;
        let last = self.last_emit_ms.load(Ordering::Relaxed);
        let due = last == u64::MAX || now.saturating_sub(last) >= PROGRESS_EMIT_INTERVAL_MS;
        due && self
            .last_emit_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// Check whether cancellation has been requested.
    async fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::SeqCst)
    }

    /// Download a single file with streaming, emitting progress events.
    /// Progress uses the Downloader's atomic `cumulative_downloaded` and `grand_total`
    /// so the frontend sees one continuous progress bar across all download phases.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_one(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        _total_downloaded: &mut u64,
        _total_bytes_all: u64,
    ) -> Result<(), DownloadError> {
        self.download_one_inner(
            &self.client,
            3,
            url,
            dest,
            file_path,
            file_size,
            file_index,
            file_count,
            _total_downloaded,
            _total_bytes_all,
            false,
            false,
            false,
            false,
            false,
            None,
        )
        .await
        .map(|_| ())
    }

    /// Streaming download into a `.part` file that computes requested digests
    /// inline while writing, avoiding post-download disk re-reads for hash
    /// verification and ownership tracking. Caller must activate or remove
    /// `dest` on `Ok`; on `Err` the partial file is still recorded for cleanup.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_partial_with_hashes(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        _total_downloaded: &mut u64,
        _total_bytes_all: u64,
        want_sha1: bool,
        want_sha256: bool,
    ) -> Result<DownloadDigests, DownloadError> {
        self.download_one_inner(
            &self.client,
            3,
            url,
            dest,
            file_path,
            file_size,
            file_index,
            file_count,
            _total_downloaded,
            _total_bytes_all,
            want_sha1,
            want_sha256,
            false,
            true,
            false,
            None,
        )
        .await
    }

    /// Resumable streaming download computing SHA-256 and/or SHA-512 inline, keeping `.part`
    /// on cancel or transient drop so slow connections resume cleanly on retry.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_partial_resumable(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        want_sha256: bool,
        want_sha512: bool,
        fast: bool,
    ) -> Result<DownloadDigests, DownloadError> {
        self.download_partial_resumable_from_source(
            url,
            dest,
            file_path,
            file_size,
            file_index,
            file_count,
            want_sha256,
            want_sha512,
            fast,
            None,
        )
        .await
    }

    /// Like [`Self::download_partial_resumable`], attaching an explicit
    /// CDN/mirror label to emitted progress payloads (defaults to the URL host
    /// when `None`).
    #[allow(clippy::too_many_arguments)]
    pub async fn download_partial_resumable_from_source(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        want_sha256: bool,
        want_sha512: bool,
        fast: bool,
        source_label: Option<&str>,
    ) -> Result<DownloadDigests, DownloadError> {
        let mut downloaded = 0u64;
        self.download_one_inner(
            if fast {
                Self::fast_client()
            } else {
                &self.client
            },
            if fast { 1 } else { 3 },
            url,
            dest,
            file_path,
            file_size,
            file_index,
            file_count,
            &mut downloaded,
            file_size,
            false,
            want_sha256,
            want_sha512,
            true,
            true,
            source_label,
        )
        .await
    }

    /// Fetch a single inclusive byte range (`Range: bytes=start-end`) into memory.
    /// Never uses multi-range (Cloudflare R2 rejects multi-range with HTTP 400).
    pub async fn fetch_single_range(
        &self,
        url: &str,
        start: u64,
        end_inclusive: u64,
        file_path: &str,
        fast: bool,
    ) -> Result<Vec<u8>, DownloadError> {
        self.fetch_single_range_from_source(url, start, end_inclusive, file_path, fast, None)
            .await
    }

    /// Like [`Self::fetch_single_range`], attaching an explicit CDN/mirror
    /// label to progress.
    pub async fn fetch_single_range_from_source(
        &self,
        url: &str,
        start: u64,
        end_inclusive: u64,
        file_path: &str,
        fast: bool,
        source_label: Option<&str>,
    ) -> Result<Vec<u8>, DownloadError> {
        if end_inclusive < start {
            return Err(DownloadError::Other("Invalid empty byte range".into()));
        }
        let resolved_source = resolve_source_label(source_label, url);
        let expected_len = (end_inclusive - start + 1) as usize;
        let client = if fast {
            Self::fast_client()
        } else {
            &self.client
        };
        let max_attempts: u64 = if fast { 1 } else { 3 };
        let mut last_error = "range fetch failed".to_string();
        let credit_key = range_key(file_path, start, end_inclusive);

        let _permit = self
            .net_semaphore
            .acquire()
            .await
            .map_err(|_| DownloadError::Other("Download cancelled".into()))?;

        for attempt in 1..=max_attempts {
            if self.is_cancelled().await {
                return Err(DownloadError::Other("Download cancelled".into()));
            }
            let response = match client
                .get(url)
                .header(
                    reqwest::header::RANGE,
                    format!("bytes={start}-{end_inclusive}"),
                )
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    last_error = err.to_string();
                    if attempt < max_attempts {
                        tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                        continue;
                    }
                    break;
                }
            };
            let status = response.status();
            if status != reqwest::StatusCode::PARTIAL_CONTENT {
                last_error = format!("Expected HTTP 206 for range request, got {status}");
                let transient = status.is_server_error()
                    || status == reqwest::StatusCode::REQUEST_TIMEOUT
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
                if transient && attempt < max_attempts {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                    continue;
                }
                break;
            }
            let mut buf = Vec::with_capacity(expected_len);
            let mut stream = response.bytes_stream();
            let mut failed = false;
            while let Some(chunk) = stream.next().await {
                if self.is_cancelled().await {
                    return Err(DownloadError::Other("Download cancelled".into()));
                }
                match chunk {
                    Ok(bytes) => {
                        if buf.len().saturating_add(bytes.len()) > expected_len {
                            last_error = format!(
                                "Range response exceeded expected {expected_len} bytes for {file_path}"
                            );
                            failed = true;
                            break;
                        }
                        self.record_network_bytes(bytes.len());
                        buf.extend_from_slice(&bytes);
                        let received = buf.len() as u64;
                        let delta = {
                            let mut credits = self.credits();
                            let credited = credits.entry(credit_key.clone()).or_insert(0);
                            let delta = received.saturating_sub(*credited);
                            *credited += delta;
                            delta
                        };
                        if delta > 0 {
                            self.record_progress_bytes_from_source(
                                delta,
                                file_path,
                                0,
                                0,
                                buf.len() as u64,
                                expected_len as u64,
                                resolved_source.as_deref(),
                            );
                        }
                    }
                    Err(err) => {
                        last_error = err.to_string();
                        failed = true;
                        break;
                    }
                }
            }
            if !failed && buf.len() == expected_len {
                return Ok(buf);
            }
            if !failed {
                last_error = format!(
                    "Range length mismatch for {file_path}: expected {expected_len}, got {}",
                    buf.len()
                );
            }
            if attempt < max_attempts {
                tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
            }
        }
        Err(DownloadError::Other(format!(
            "Range download failed for {file_path}: {last_error}"
        )))
    }

    /// Download a large file (`>= 16 MiB`) using `streams` parallel single-range `.seg{i}`
    /// files, resuming completed/partial segments across disconnects, then stitching
    /// sequentially into `dest` while computing SHA-256 and/or SHA-512 inline.
    /// Falls back cleanly to single-stream download if the server rejects HTTP 206 ranges.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_ranged_parallel(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        streams: usize,
        file_index: usize,
        file_count: usize,
        want_sha256: bool,
        want_sha512: bool,
    ) -> Result<DownloadDigests, DownloadError> {
        self.download_ranged_parallel_from_source(
            url,
            dest,
            file_path,
            file_size,
            streams,
            file_index,
            file_count,
            want_sha256,
            want_sha512,
            None,
        )
        .await
    }

    /// Like [`Self::download_ranged_parallel`], attaching an explicit
    /// CDN/mirror label to progress.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_ranged_parallel_from_source(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        streams: usize,
        file_index: usize,
        file_count: usize,
        want_sha256: bool,
        want_sha512: bool,
        source_label: Option<&str>,
    ) -> Result<DownloadDigests, DownloadError> {
        let streams = streams.clamp(1, 4);
        if streams <= 1 || file_size < 4 * 1024 * 1024 {
            return self
                .download_partial_resumable_from_source(
                    url,
                    dest,
                    file_path,
                    file_size,
                    file_index,
                    file_count,
                    want_sha256,
                    want_sha512,
                    false,
                    source_label,
                )
                .await;
        }
        if let Some(parent) = dest.parent() {
            if !parent.is_dir() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let seg_size = file_size.div_ceil(streams as u64);
        let mut ranges: Vec<(usize, u64, u64, PathBuf)> = Vec::with_capacity(streams);
        for i in 0..streams {
            let start = (i as u64) * seg_size;
            if start >= file_size {
                break;
            }
            let end = ((start + seg_size).min(file_size)) - 1;
            let mut seg_name = dest.as_os_str().to_os_string();
            seg_name.push(format!(".seg{i}"));
            ranges.push((i, start, end, PathBuf::from(seg_name)));
        }

        let seg_results: Vec<Result<(), DownloadError>> =
            futures_util::stream::iter(ranges.clone())
                .map(|(_, start, end, seg_path)| async move {
                    self.download_range_segment(
                        url,
                        &seg_path,
                        start,
                        end,
                        file_path,
                        file_index,
                        file_count,
                        source_label,
                    )
                    .await
                })
                .buffer_unordered(streams)
                .collect()
                .await;

        let mut unsupported_range = false;
        let mut first_err: Option<DownloadError> = None;
        for res in seg_results {
            if let Err(err) = res {
                let msg = err.to_string();
                if msg.contains("RANGE_UNSUPPORTED") {
                    unsupported_range = true;
                }
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        let seg_paths: Vec<PathBuf> = ranges.iter().map(|(_, _, _, p)| p.clone()).collect();
        self.move_credits(&seg_paths, dest);
        if unsupported_range {
            for seg_path in &seg_paths {
                let _ = std::fs::remove_file(seg_path);
            }
            return self
                .download_partial_resumable_from_source(
                    url,
                    dest,
                    file_path,
                    file_size,
                    file_index,
                    file_count,
                    want_sha256,
                    want_sha512,
                    false,
                    source_label,
                )
                .await;
        }
        if let Some(err) = first_err {
            return Err(err);
        }

        let dest_owned = dest.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<DownloadDigests, DownloadError> {
            use std::io::{Read, Write};
            let out = std::fs::File::create(&dest_owned)?;
            let mut writer = std::io::BufWriter::with_capacity(STREAM_BUF_LEN, out);
            let mut sha256 = want_sha256.then(<sha2::Sha256 as sha2::Digest>::new);
            let mut sha512 = want_sha512.then(<sha2::Sha512 as sha2::Digest>::new);
            let mut buf = [0u8; STREAM_BUF_LEN];
            let mut total = 0u64;
            for seg in &seg_paths {
                let mut reader = std::fs::File::open(seg)?;
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    if let Some(ref mut h) = sha256 {
                        use sha2::Digest;
                        h.update(&buf[..n]);
                    }
                    if let Some(ref mut h) = sha512 {
                        use sha2::Digest;
                        h.update(&buf[..n]);
                    }
                    if let Err(err) = writer.write_all(&buf[..n]) {
                        drop(writer);
                        let _ = std::fs::remove_file(&dest_owned);
                        return Err(err.into());
                    }
                    total += n as u64;
                }
                drop(reader);
                // Remove each segment immediately after stitching to keep peak disk near 1x file size.
                let _ = std::fs::remove_file(seg);
            }
            writer.flush()?;
            drop(writer);
            if total != file_size {
                let _ = std::fs::remove_file(&dest_owned);
                return Err(DownloadError::Other(format!(
                    "Stitched size mismatch: expected {file_size}, got {total}"
                )));
            }
            Ok(DownloadDigests {
                sha1: None,
                sha256: sha256.map(|h| {
                    use sha2::Digest;
                    hex_digest(&h.finalize())
                }),
                sha512: sha512.map(|h| {
                    use sha2::Digest;
                    hex_digest(&h.finalize())
                }),
            })
        })
        .await
        .map_err(|e| DownloadError::Other(format!("Segment stitch failed: {e}")))?
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_range_segment(
        &self,
        url: &str,
        seg_path: &Path,
        start: u64,
        end_inclusive: u64,
        file_path: &str,
        file_index: usize,
        file_count: usize,
        source_label: Option<&str>,
    ) -> Result<(), DownloadError> {
        let resolved_source = resolve_source_label(source_label, url);
        let expected_len = end_inclusive - start + 1;
        let mut have = std::fs::metadata(seg_path).map(|m| m.len()).unwrap_or(0);
        if have > expected_len {
            let _ = std::fs::remove_file(seg_path);
            have = 0;
        }
        let mut seg_credited = {
            let mut map = self
                .credited_partials
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prev = *map.get(seg_path).unwrap_or(&0);
            if have > prev {
                let delta = have - prev;
                map.insert(seg_path.to_path_buf(), have);
                drop(map);
                self.record_progress_bytes(
                    delta,
                    file_path,
                    file_index,
                    file_count,
                    have,
                    expected_len,
                );
                have
            } else {
                prev
            }
        };
        if have == expected_len {
            return Ok(());
        }

        let _permit = self
            .net_semaphore
            .acquire()
            .await
            .map_err(|_| DownloadError::Other("Download cancelled".into()))?;

        let mut last_error = "segment download failed".to_string();
        for attempt in 1..=3u64 {
            if self.is_cancelled().await {
                return Err(DownloadError::Other("Download cancelled".into()));
            }
            let req_start = start + have;
            let response = match self
                .client
                .get(url)
                .header(
                    reqwest::header::RANGE,
                    format!("bytes={req_start}-{end_inclusive}"),
                )
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    last_error = err.to_string();
                    if attempt < 3 {
                        tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                        continue;
                    }
                    break;
                }
            };
            let status = response.status();
            if status == reqwest::StatusCode::OK
                || status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
            {
                return Err(DownloadError::Other("RANGE_UNSUPPORTED".into()));
            }
            if status != reqwest::StatusCode::PARTIAL_CONTENT {
                last_error = format!("HTTP status {status}");
                let transient = status.is_server_error()
                    || status == reqwest::StatusCode::REQUEST_TIMEOUT
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
                if transient && attempt < 3 {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                    continue;
                }
                break;
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true);
            if have > 0 {
                opts.append(true);
            } else {
                opts.truncate(true);
            }
            let file = opts.open(seg_path)?;
            let mut writer = std::io::BufWriter::with_capacity(STREAM_BUF_LEN, file);
            let mut stream = response.bytes_stream();
            let mut stream_failed = false;
            while let Some(chunk) = stream.next().await {
                if self.is_cancelled().await {
                    let _ = std::io::Write::flush(&mut writer);
                    return Err(DownloadError::Other("Download cancelled".into()));
                }
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(err) => {
                        last_error = err.to_string();
                        stream_failed = true;
                        break;
                    }
                };
                self.record_network_bytes(chunk.len());
                std::io::Write::write_all(&mut writer, &chunk)?;
                have += chunk.len() as u64;
                if have > seg_credited {
                    let delta = have - seg_credited;
                    seg_credited = have;
                    self.credited_partials
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(seg_path.to_path_buf(), seg_credited);
                    self.record_progress_bytes_from_source(
                        delta,
                        file_path,
                        file_index,
                        file_count,
                        have,
                        expected_len,
                        resolved_source.as_deref(),
                    );
                }
            }
            std::io::Write::flush(&mut writer)?;
            if !stream_failed && have == expected_len {
                return Ok(());
            }
            if !stream_failed {
                last_error = format!("Segment size mismatch: expected {expected_len}, got {have}");
            }
            if attempt < 3 {
                tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
            }
        }
        Err(DownloadError::Other(format!(
            "Segment failed for {file_path}: {last_error}"
        )))
    }

    /// Fast-failover variant of [`Self::download_partial_with_hashes`].
    #[allow(clippy::too_many_arguments)]
    pub async fn download_partial_fast_with_hashes(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        _total_downloaded: &mut u64,
        _total_bytes_all: u64,
        want_sha1: bool,
        want_sha256: bool,
    ) -> Result<DownloadDigests, DownloadError> {
        self.download_one_inner(
            Self::fast_client(),
            1,
            url,
            dest,
            file_path,
            file_size,
            file_index,
            file_count,
            _total_downloaded,
            _total_bytes_all,
            want_sha1,
            want_sha256,
            false,
            true,
            false,
            None,
        )
        .await
    }

    /// Fast-failover variant for a source with a fallback behind it: one
    /// attempt on the 3s-connect / 5s-read client so a blackholed pack host
    /// hands off to GitHub in ~5s instead of stalling the install.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_one_fast(
        &self,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        _total_downloaded: &mut u64,
        _total_bytes_all: u64,
    ) -> Result<(), DownloadError> {
        self.download_one_inner(
            Self::fast_client(),
            1,
            url,
            dest,
            file_path,
            file_size,
            file_index,
            file_count,
            _total_downloaded,
            _total_bytes_all,
            false,
            false,
            false,
            false,
            false,
            None,
        )
        .await
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_one_inner(
        &self,
        client: &Client,
        max_attempts: u64,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        _total_downloaded: &mut u64,
        _total_bytes_all: u64,
        want_sha1: bool,
        want_sha256: bool,
        want_sha512: bool,
        skip_guard_on_ok: bool,
        keep_partial_on_cancel: bool,
        source_label: Option<&str>,
    ) -> Result<DownloadDigests, DownloadError> {
        let finish_write = (self.guard_sink)(dest);
        let result = self
            .download_one_uncounted(
                client,
                max_attempts,
                url,
                dest,
                file_path,
                file_size,
                file_index,
                file_count,
                _total_downloaded,
                _total_bytes_all,
                want_sha1,
                want_sha256,
                want_sha512,
                keep_partial_on_cancel,
                source_label,
            )
            .await;
        if !(skip_guard_on_ok && result.is_ok()) {
            finish_write();
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_one_uncounted(
        &self,
        client: &Client,
        max_attempts: u64,
        url: &str,
        dest: &Path,
        file_path: &str,
        file_size: u64,
        file_index: usize,
        file_count: usize,
        _total_downloaded: &mut u64,
        _total_bytes_all: u64,
        want_sha1: bool,
        want_sha256: bool,
        want_sha512: bool,
        keep_partial_on_cancel: bool,
        source_label: Option<&str>,
    ) -> Result<DownloadDigests, DownloadError> {
        let resolved_source = resolve_source_label(source_label, url);
        let _permit = self
            .net_semaphore
            .acquire()
            .await
            .map_err(|_| DownloadError::Other("Download cancelled".into()))?;
        log::info!("Downloading: {file_path} ({file_size} bytes)");
        // Ensure parent directory exists
        if let Some(parent) = dest.parent() {
            if !parent.is_dir() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let mut file_bytes = std::fs::metadata(dest)
            .map(|value| value.len())
            .unwrap_or(0);
        if file_size > 0 && file_bytes > file_size {
            std::fs::remove_file(dest)?;
            file_bytes = 0;
        }
        let mut credited = {
            let mut map = self
                .credited_partials
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prev = *map.get(dest).unwrap_or(&0);
            if file_bytes > prev {
                let delta = file_bytes - prev;
                *_total_downloaded += delta;
                self.cumulative_downloaded
                    .fetch_add(delta, Ordering::Relaxed);
                if file_size == 0 {
                    self.count_discovered_size(dest, file_bytes, false);
                }
                map.insert(dest.to_path_buf(), file_bytes);
                file_bytes
            } else {
                prev
            }
        };
        let start = Instant::now();
        let mut discovered_total: u64 = 0;
        let mut last_error = "download failed".to_string();

        for attempt in 1..=max_attempts.max(1) {
            if self.is_cancelled().await {
                if !keep_partial_on_cancel {
                    let _ = std::fs::remove_file(dest);
                }
                return Err(DownloadError::Other("Download cancelled".to_string()));
            }
            if file_size > 0 && file_bytes == file_size {
                return Ok(DownloadDigests {
                    sha1: want_sha1.then(|| Self::sha1_file(dest)).transpose()?,
                    sha256: want_sha256.then(|| Self::sha256_file(dest)).transpose()?,
                    sha512: want_sha512.then(|| Self::sha512_file(dest)).transpose()?,
                });
            }

            let resume_from = file_bytes;
            let mut request = client.get(url);
            if resume_from > 0 {
                request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    last_error = error.to_string();
                    if attempt < max_attempts.max(1) {
                        self.emit_retry(file_path, attempt + 1);
                        tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                        continue;
                    }
                    break;
                }
            };
            let status = response.status();
            if !status.is_success() {
                last_error = format!("HTTP status {status}");
                let transient = status.is_server_error()
                    || status == reqwest::StatusCode::REQUEST_TIMEOUT
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
                if transient && attempt < max_attempts.max(1) {
                    self.emit_retry(file_path, attempt + 1);
                    tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                    continue;
                }
                break;
            }

            let resumed = resume_from > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT;
            if resumed {
                let expected = format!("bytes {resume_from}-");
                let valid = response
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.starts_with(&expected));
                if !valid {
                    return Err(DownloadError::Other(format!(
                        "Invalid range response for {file_path}"
                    )));
                }
            } else if resume_from > 0 {
                file_bytes = 0;
            }

            if file_size == 0 && discovered_total == 0 {
                if let Some(cl) = response.content_length().filter(|&n| n > 0) {
                    let total = if resumed {
                        resume_from.saturating_add(cl)
                    } else {
                        cl
                    };
                    discovered_total = total;
                    self.count_discovered_size(dest, total.max(credited), true);
                }
            }
            let effective_file_size = if file_size > 0 {
                file_size
            } else {
                discovered_total
            };

            let mut options = std::fs::OpenOptions::new();
            options.create(true).write(true);
            if resumed {
                options.append(true);
            } else {
                options.truncate(true);
            }
            let file = options.open(dest)?;
            let mut writer = std::io::BufWriter::with_capacity(STREAM_BUF_LEN, file);
            let mut sha1_hasher = (!resumed && want_sha1).then(<sha1::Sha1 as sha1::Digest>::new);
            let mut sha256_hasher =
                (!resumed && want_sha256).then(<sha2::Sha256 as sha2::Digest>::new);
            let mut sha512_hasher =
                (!resumed && want_sha512).then(<sha2::Sha512 as sha2::Digest>::new);
            let mut stream = response.bytes_stream();
            let mut stream_failed = false;

            while let Some(chunk) = stream.next().await {
                if self.is_cancelled().await {
                    let _ = std::io::Write::flush(&mut writer);
                    drop(writer);
                    if !keep_partial_on_cancel {
                        let _ = std::fs::remove_file(dest);
                    }
                    self.credited_partials
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(dest.to_path_buf(), credited);
                    return Err(DownloadError::Other("Download cancelled".to_string()));
                }
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        last_error = error.to_string();
                        stream_failed = true;
                        break;
                    }
                };
                if let Some(ref mut hasher) = sha1_hasher {
                    use sha1::Digest;
                    hasher.update(&chunk);
                }
                if let Some(ref mut hasher) = sha256_hasher {
                    use sha2::Digest;
                    hasher.update(&chunk);
                }
                if let Some(ref mut hasher) = sha512_hasher {
                    use sha2::Digest;
                    hasher.update(&chunk);
                }
                self.record_network_bytes(chunk.len());
                std::io::Write::write_all(&mut writer, &chunk)?;
                file_bytes += chunk.len() as u64;
                if file_bytes > credited {
                    let delta = file_bytes - credited;
                    credited = file_bytes;
                    *_total_downloaded += delta;
                    self.cumulative_downloaded
                        .fetch_add(delta, Ordering::Relaxed);
                    if file_size == 0 && discovered_total == 0 {
                        self.count_discovered_size(dest, credited, false);
                    }
                }

                let elapsed = start.elapsed().as_secs_f64();
                let speed = if elapsed > 0.0 {
                    (file_bytes as f64 / elapsed) as u64
                } else {
                    0
                };
                let cumulative = self.cumulative_downloaded.load(Ordering::Relaxed);
                let (grand, raised) = self.sync_grand_total(cumulative);
                let allow_completion_bypass = !raised && (file_size > 0 || discovered_total > 0);
                if self.should_emit(cumulative, grand, allow_completion_bypass) {
                    self.emit_progress(
                        file_path,
                        file_index,
                        file_count,
                        file_bytes,
                        effective_file_size,
                        cumulative,
                        grand,
                        speed,
                        resolved_source.as_deref(),
                    );
                }
            }
            std::io::Write::flush(&mut writer)?;
            drop(writer);

            if !stream_failed && (file_size == 0 || file_bytes == file_size) {
                if file_size == 0 && discovered_total == 0 && file_bytes > 0 {
                    discovered_total = file_bytes;
                    self.count_discovered_size(dest, file_bytes.max(credited), true);
                    let cumulative = self.cumulative_downloaded.load(Ordering::Relaxed);
                    let grand = self.grand_total.load(Ordering::Relaxed);
                    let elapsed = start.elapsed().as_secs_f64();
                    let speed = if elapsed > 0.0 {
                        (file_bytes as f64 / elapsed) as u64
                    } else {
                        0
                    };
                    self.emit_progress(
                        file_path,
                        file_index,
                        file_count,
                        file_bytes,
                        discovered_total,
                        cumulative,
                        grand,
                        speed,
                        resolved_source.as_deref(),
                    );
                }
                self.credited_partials
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(dest.to_path_buf(), credited);
                let sha1 = if want_sha1 {
                    match sha1_hasher {
                        Some(hasher) => {
                            use sha1::Digest;
                            Some(hex_digest(&hasher.finalize()))
                        }
                        None => Some(Self::sha1_file(dest)?),
                    }
                } else {
                    None
                };
                let sha256 = if want_sha256 {
                    match sha256_hasher {
                        Some(hasher) => {
                            use sha2::Digest;
                            Some(hex_digest(&hasher.finalize()))
                        }
                        None => Some(Self::sha256_file(dest)?),
                    }
                } else {
                    None
                };
                let sha512 = if want_sha512 {
                    match sha512_hasher {
                        Some(hasher) => {
                            use sha2::Digest;
                            Some(hex_digest(&hasher.finalize()))
                        }
                        None => Some(Self::sha512_file(dest)?),
                    }
                } else {
                    None
                };
                return Ok(DownloadDigests {
                    sha1,
                    sha256,
                    sha512,
                });
            }
            if !stream_failed {
                last_error = format!(
                    "Size mismatch for {file_path}: expected {file_size}, got {file_bytes}"
                );
            }
            if file_size > 0 && file_bytes > file_size {
                break;
            }
            if attempt < max_attempts.max(1) {
                self.emit_retry(file_path, attempt + 1);
                tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
            }
        }

        self.credited_partials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dest.to_path_buf(), credited);
        if !keep_partial_on_cancel {
            let _ = std::fs::remove_file(dest);
        }
        Err(DownloadError::Other(format!(
            "Download failed for {file_path} after {max_attempts} attempts: {last_error}"
        )))
    }

    fn emit_retry(&self, file_path: &str, attempt: u64) {
        (self.retry_sink)(file_path.to_string(), attempt);
    }

    /// Deliver a progress event to the shell via the progress sink.
    #[allow(clippy::too_many_arguments)]
    fn emit_progress(
        &self,
        file_path: &str,
        file_index: usize,
        file_count: usize,
        bytes_downloaded: u64,
        file_bytes_total: u64,
        total_bytes_downloaded: u64,
        total_bytes_all: u64,
        speed_bytes_per_sec: u64,
        source: Option<&str>,
    ) {
        let total_bytes_all = if total_bytes_all > 0 {
            total_bytes_all.max(total_bytes_downloaded)
        } else {
            0
        };
        let payload = DownloadProgressPayload {
            unit: ProgressUnit::Bytes,
            file_path: file_path.to_string(),
            file_index,
            file_count,
            bytes_downloaded,
            file_bytes_total,
            total_bytes_downloaded,
            total_bytes_all,
            speed_bytes_per_sec,
            network_bytes: self.network_bytes.load(Ordering::Relaxed),
            total_known: self.total_known(),
            source: source.map(str::to_owned),
        };
        (self.progress_sink)(payload);
    }

    /// Compute the SHA-256 hex digest of a file using a 64 KiB streaming buffer.
    pub fn sha256_file(path: &Path) -> Result<String, DownloadError> {
        use sha2::Digest;
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = sha2::Sha256::new();
        let mut buf = [0u8; STREAM_BUF_LEN];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_digest(&hasher.finalize()))
    }

    /// Compute the SHA-512 hex digest of a file using a 64 KiB streaming buffer.
    pub fn sha512_file(path: &Path) -> Result<String, DownloadError> {
        use sha2::Digest;
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = sha2::Sha512::new();
        let mut buf = [0u8; STREAM_BUF_LEN];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_digest(&hasher.finalize()))
    }

    /// Compute the SHA-1 hex digest of a file (Mojang version metadata pins SHA-1).
    pub fn sha1_file(path: &Path) -> Result<String, DownloadError> {
        use sha1::Digest;
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = sha1::Sha1::new();
        let mut buf = [0u8; STREAM_BUF_LEN];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_digest(&hasher.finalize()))
    }

    /// Compute the MD5 hex digest of a file (legacy packwiz fallback entries).
    pub fn md5_file(path: &Path) -> Result<String, DownloadError> {
        use md5::Digest;
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = md5::Md5::new();
        let mut buf = [0u8; STREAM_BUF_LEN];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_digest(&hasher.finalize()))
    }
}

pub fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            write!(hex, "{byte:02x}").expect("formatting into a String cannot fail");
            hex
        })
}

pub fn partial_path(path: &Path) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".part");
    PathBuf::from(value)
}

/// Remove stale `.part` files (delegates to the installed-files ownership tracker).
pub fn cleanup_partials(game_dir: &Path) {
    crate::installed_files::cleanup_partials(game_dir);
}

pub fn activate_partial(partial: &Path, destination: &Path) -> Result<(), std::io::Error> {
    activate_partial_with_sha256(partial, destination, None)
}

pub fn activate_partial_with_sha256(
    partial: &Path,
    destination: &Path,
    sha256: Option<&str>,
) -> Result<(), std::io::Error> {
    let owned = crate::installed_files::Write::new(destination);
    if !destination.exists() {
        std::fs::rename(partial, destination)?;
        owned.finish_with_sha256(sha256);
        return Ok(());
    }
    let backup = partial_path(destination).with_extension("backup");
    let _ = std::fs::remove_file(&backup);
    std::fs::rename(destination, &backup)?;
    if let Err(error) = std::fs::rename(partial, destination) {
        let _ = std::fs::rename(&backup, destination);
        return Err(error);
    }
    let _ = std::fs::remove_file(backup);
    owned.finish_with_sha256(sha256);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_emit_is_throttled_but_the_final_event_always_fires() {
        use std::sync::Mutex;

        let seen: Arc<Mutex<Vec<DownloadProgressPayload>>> = Arc::new(Mutex::new(Vec::new()));
        let progress_sink: ProgressSink = {
            let seen = seen.clone();
            Arc::new(move |payload| seen.lock().unwrap().push(payload))
        };
        let retry_sink: RetrySink = Arc::new(|_, _| {});
        let downloader = Downloader::new(progress_sink, retry_sink, noop_guard_sink());
        downloader.add_grand_total(1000);

        // First emit after the throttle window passes, then an immediate
        // re-emit is suppressed — same 40 ms gate as the engine loop.
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(downloader.should_emit(10, 1000, true));
        assert!(!downloader.should_emit(11, 1000, true));
        // Overshoot (allow_completion_bypass = false) stays throttled instead of flooding UI.
        let (synced, raised) = downloader.sync_grand_total(1200);
        assert_eq!(synced, 1200);
        assert!(raised);
        assert!(!downloader.should_emit(1200, synced, !raised));
        // Known-total completion always emits, even inside the throttle window.
        assert!(downloader.should_emit(1200, 1200, true));

        downloader.emit_progress("mods/a.jar", 1, 2, 3, 4, 5, 6, 7, Some("cdn.modrinth.com"));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].file_path, "mods/a.jar");
        assert_eq!(seen[0].total_bytes_all, 6);
        assert_eq!(seen[0].source.as_deref(), Some("cdn.modrinth.com"));
    }

    #[test]
    fn progress_payload_matches_frontend_keys() {
        let value = serde_json::to_value(DownloadProgressPayload {
            unit: ProgressUnit::Bytes,
            file_path: "mods/a.jar".into(),
            file_index: 1,
            file_count: 2,
            bytes_downloaded: 3,
            file_bytes_total: 4,
            total_bytes_downloaded: 5,
            total_bytes_all: 6,
            speed_bytes_per_sec: 7,
            network_bytes: 8,
            total_known: true,
            source: None,
        })
        .unwrap();

        assert!(value.get("totalBytesAll").is_some());
        assert!(value.get("total_bytes_all").is_none());
        assert_eq!(value["unit"], "bytes");
        let files =
            serde_json::to_value(DownloadProgressPayload::files("large.jar".into(), 99, 100))
                .unwrap();
        assert_eq!(files["unit"], "files");
        assert_eq!(files["fileIndex"], 99);
        assert_eq!(files["fileCount"], 100);
        assert_eq!(files["totalBytesDownloaded"], 0);
        assert_eq!(files["totalBytesAll"], 0);
    }

    #[test]
    fn sha256_streams_files_and_failed_activation_restores_the_previous_file() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("artifact.jar");
        std::fs::write(&destination, b"abc").unwrap();
        assert_eq!(
            Downloader::sha256_file(&destination).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let large = temp.path().join("large.jar");
        std::fs::write(&large, vec![b'a'; 1_000_000]).unwrap();
        assert_eq!(
            Downloader::sha256_file(&large).unwrap(),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        let partial = partial_path(&destination);
        assert!(activate_partial(&partial, &destination).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"abc");
        std::fs::write(&partial, b"new").unwrap();
        activate_partial(&partial, &destination).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        assert!(!partial.exists());
    }

    #[test]
    fn cleanup_preserves_packwiz_resume_files() {
        let game = tempfile::tempdir().unwrap();
        let cache = game.path().join(".packwiz-downloads");
        std::fs::create_dir(&cache).unwrap();
        let resumable = cache.join("mod.partial");
        std::fs::write(&resumable, b"downloaded prefix").unwrap();
        let obsolete = game.path().join("runtime.part");
        std::fs::write(&obsolete, b"old runtime download").unwrap();
        cleanup_partials(game.path());
        assert_eq!(std::fs::read(resumable).unwrap(), b"downloaded prefix");
        assert_eq!(std::fs::read(obsolete).unwrap(), b"old runtime download");
    }

    #[test]
    fn download_one_fast_attempts_once_without_retries() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::AtomicUsize;

        let hits = Arc::new(AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits_clone = hits.clone();
        let _server = std::thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let Ok(mut stream) = stream else { break };
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head);
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 3\r\nconnection: close\r\n\r\nbad",
                );
            }
        });

        let retries = Arc::new(AtomicUsize::new(0));
        let retries_clone = retries.clone();
        let downloader = Downloader::new(
            Arc::new(|_| {}),
            Arc::new(move |_, _| {
                retries_clone.fetch_add(1, Ordering::SeqCst);
            }),
            noop_guard_sink(),
        );
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("a.jar.part");
        let mut total = 0;
        let err = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(downloader.download_one_fast(
                &format!("http://{addr}/a.jar"),
                &dest,
                "a.jar",
                0,
                1,
                1,
                &mut total,
                0,
            ))
            .unwrap_err();
        assert!(err.to_string().contains("502"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(retries.load(Ordering::SeqCst), 0);
    }

    fn silent_downloader() -> Downloader {
        Downloader::new(Arc::new(|_| {}), Arc::new(|_, _| {}), noop_guard_sink())
    }

    #[test]
    fn total_stays_unknown_until_every_phase_and_size_is_known() {
        let downloader = silent_downloader();
        assert!(downloader.total_known());
        let hold = downloader.hold_total();
        let dest = PathBuf::from("mods/a.jar.part");
        downloader.expect_unknown_sizes([dest.clone()]);
        drop(hold);
        assert!(!downloader.total_known());
        assert!(!downloader.is_network_done());
        downloader.announce_size(&dest, 100);
        assert!(downloader.total_known());
        downloader.announce_size(&dest, 900);
        downloader.announce_size(Path::new("other.part"), 900);
        assert_eq!(downloader.grand_total(), 100);
        downloader.count_discovered_size(&dest, 120, true);
        downloader.count_discovered_size(&dest, 120, true);
        assert_eq!(downloader.grand_total(), 120);
    }

    #[test]
    fn abandoned_plans_leave_only_received_bytes_in_the_total() {
        let downloader = silent_downloader();
        let dest = PathBuf::from("mods/a.jar.part");
        downloader.add_grand_total(30);
        downloader.credits().insert(range_key("a", 0, 9), 10);
        downloader.credits().insert(range_key("a", 20, 39), 5);
        downloader.replace_ranges_with_full(&dest, "a", &[(0, 9), (20, 39)], 100);
        assert_eq!(downloader.grand_total(), 100);
        assert_eq!(downloader.credits().get(&dest), Some(&15));

        downloader.abandon_planned(&dest, 100);
        assert_eq!(downloader.grand_total(), 15);
    }

    #[test]
    fn zero_size_file_retried_from_another_source_is_counted_once() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = std::thread::spawn(move || {
            for sent in [4096usize, 8192] {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 8192\r\nconnection: close\r\n\r\n",
                );
                let _ = stream.write_all(&vec![b'x'; sent]);
            }
        });
        let downloader = silent_downloader();
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("a.jar.part");
        downloader.expect_unknown_sizes([dest.clone()]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let url = format!("http://{addr}/a.jar");
        let attempt = || {
            downloader.download_partial_resumable(&url, &dest, "a.jar", 0, 1, 1, true, false, true)
        };
        assert!(runtime.block_on(attempt()).is_err());
        assert_eq!(downloader.grand_total(), 8192);
        runtime.block_on(attempt()).unwrap();
        assert_eq!(downloader.grand_total(), 8192);
        assert_eq!(downloader.cumulative_downloaded(), 8192);
        assert_eq!(
            downloader.network_bytes.load(Ordering::Relaxed),
            4096 + 8192
        );
        assert!(downloader.is_network_done());
    }

    #[test]
    fn zero_size_legacy_download_adds_content_length_and_never_exceeds_total() {
        use std::io::{Read as _, Write as _};

        let body = vec![b'x'; 8192];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body_clone = body.clone();
        let _server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head);
                let header = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body_clone.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body_clone);
            }
        });

        let seen: Arc<Mutex<Vec<DownloadProgressPayload>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let downloader = Downloader::new(
            Arc::new(move |payload| seen_clone.lock().unwrap().push(payload)),
            Arc::new(|_, _| {}),
            noop_guard_sink(),
        );
        // Simulate pre-existing Java + MC runtime total (4096 B) plus an unknown-size legacy mod (0 B).
        downloader.add_grand_total(4096);
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("legacy.jar.part");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(downloader.download_partial_resumable(
                &format!("http://{addr}/legacy.jar"),
                &dest,
                "mods/legacy.jar",
                0,
                1,
                1,
                true,
                false,
                false,
            ))
            .unwrap();

        assert_eq!(downloader.grand_total(), 4096 + 8192);
        assert_eq!(downloader.cumulative_downloaded(), 8192);
        let events = seen.lock().unwrap();
        assert!(!events.is_empty());
        for ev in events.iter() {
            assert!(
                ev.total_bytes_downloaded <= ev.total_bytes_all,
                "downloaded {} must never exceed total {}",
                ev.total_bytes_downloaded,
                ev.total_bytes_all
            );
        }
    }

    #[test]
    fn zero_size_download_without_content_length_counts_bytes_once_and_throttles() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = vec![0x7au8; 8192];
        let body_clone = body.clone();
        let _server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
                for chunk in body_clone.chunks(512) {
                    let _ = stream.write_all(chunk);
                }
            }
        });

        let seen: Arc<Mutex<Vec<DownloadProgressPayload>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let downloader = Downloader::new(
            Arc::new(move |payload| seen_clone.lock().unwrap().push(payload)),
            Arc::new(|_, _| {}),
            noop_guard_sink(),
        );
        // Pre-existing completed Java download: both grand_total and cumulative_downloaded start at 4096.
        downloader.add_grand_total(4096);
        downloader.record_progress_bytes(4096, "java.zip", 1, 2, 4096, 4096);

        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("legacy-no-cl.jar.part");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(downloader.download_partial_resumable(
                &format!("http://{addr}/legacy-no-cl.jar"),
                &dest,
                "mods/legacy-no-cl.jar",
                0,
                2,
                2,
                true,
                false,
                false,
            ))
            .unwrap();

        assert_eq!(
            downloader.grand_total(),
            4096 + 8192,
            "unknown-length bytes must be counted once in grand_total"
        );
        assert_eq!(downloader.cumulative_downloaded(), 4096 + 8192);
        assert!(
            downloader.is_network_done(),
            "is_network_done must turn true once the unknown-length file completes"
        );
        let events = seen.lock().unwrap();
        assert!(!events.is_empty());
        for ev in events.iter() {
            assert!(
                ev.total_bytes_downloaded <= ev.total_bytes_all,
                "downloaded {} must never exceed total {}",
                ev.total_bytes_downloaded,
                ev.total_bytes_all
            );
        }
    }

    #[test]
    fn fetch_single_range_retry_does_not_double_count_progress_bytes() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = attempts.clone();
        let _server = std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let Ok(mut stream) = stream else { break };
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head);
                let n = attempts_clone.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // First attempt sends only half of the requested 100 bytes then drops.
                    let _ = stream.write_all(
                        b"HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-99/200\r\ncontent-length: 100\r\nconnection: close\r\n\r\n",
                    );
                    let _ = stream.write_all(&[b'a'; 50]);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-99/200\r\ncontent-length: 100\r\nconnection: close\r\n\r\n",
                    );
                    let _ = stream.write_all(&[b'a'; 100]);
                }
            }
        });

        let downloader = Downloader::new(Arc::new(|_| {}), Arc::new(|_, _| {}), noop_guard_sink());
        downloader.add_grand_total(100);
        let data = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(downloader.fetch_single_range(
                &format!("http://{addr}/mod.jar"),
                0,
                99,
                "mods/mod.jar",
                false,
            ))
            .unwrap();
        assert_eq!(data.len(), 100);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            downloader.cumulative_downloaded(),
            100,
            "range retry must not double-count previously received bytes"
        );
    }

    #[test]
    fn download_emits_explicit_source_or_url_host() {
        use std::io::{Read as _, Write as _};

        assert_eq!(
            source_label_for_url("https://cdn.modrinth.com/data/abc/versions/1/mod.jar").as_deref(),
            Some("cdn.modrinth.com")
        );
        assert_eq!(source_label_for_url("not-a-url"), None);

        let body = vec![b'z'; 4096];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body_clone = body.clone();
        let _server = std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let Ok(mut stream) = stream else { break };
                let mut head = [0u8; 1024];
                let _ = stream.read(&mut head);
                let header = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body_clone.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body_clone);
            }
        });

        let seen: Arc<Mutex<Vec<DownloadProgressPayload>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let downloader = Downloader::new(
            Arc::new(move |payload| seen_clone.lock().unwrap().push(payload)),
            Arc::new(|_, _| {}),
            noop_guard_sink(),
        );
        let temp = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        downloader.add_grand_total(body.len() as u64);
        rt.block_on(downloader.download_partial_resumable_from_source(
            &format!("http://{addr}/mirrored.jar"),
            &temp.path().join("mirrored.jar.part"),
            "mods/mirrored.jar",
            body.len() as u64,
            1,
            2,
            true,
            false,
            false,
            Some("Cloudflare R2"),
        ))
        .unwrap();

        downloader.add_grand_total(body.len() as u64);
        rt.block_on(downloader.download_partial_resumable(
            &format!("http://{addr}/external.jar"),
            &temp.path().join("external.jar.part"),
            "mods/external.jar",
            body.len() as u64,
            2,
            2,
            true,
            false,
            false,
        ))
        .unwrap();

        let events = seen.lock().unwrap();
        let mirrored_sources: Vec<_> = events
            .iter()
            .filter(|e| e.file_path == "mods/mirrored.jar")
            .filter_map(|e| e.source.as_deref())
            .collect();
        assert!(
            !mirrored_sources.is_empty() && mirrored_sources.iter().all(|s| *s == "Cloudflare R2"),
            "expected explicit mirror label, got {mirrored_sources:?}"
        );
        let external_sources: Vec<_> = events
            .iter()
            .filter(|e| e.file_path == "mods/external.jar")
            .filter_map(|e| e.source.as_deref())
            .collect();
        assert!(
            !external_sources.is_empty() && external_sources.iter().all(|s| *s == "127.0.0.1"),
            "expected derived URL host label, got {external_sources:?}"
        );
    }
}
