use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use axum::http::{HeaderMap, StatusCode, header};
use bytes::Bytes;
use dashmap::DashMap;
use moka::future::Cache;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use uuid::Uuid;

use crate::error::{AppError, ErrorCode};

/// Cached media artifact stored across L1 (RAM) and L2 (disk).
#[derive(Debug, Clone)]
pub struct CachedArtifact {
    pub bytes: Bytes,
    pub content_type: &'static str,
}

/// Summary of a disk cache eviction pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvictionStats {
    pub files_removed: usize,
    pub bytes_freed: u64,
    pub remaining_bytes: u64,
}

#[derive(Debug, Clone)]
struct FlightError {
    status: StatusCode,
    code: ErrorCode,
    message: String,
    action: Option<String>,
    resource: Option<String>,
}

impl FlightError {
    fn from_app_error(err: &AppError) -> Self {
        Self {
            status: err.status,
            code: err.code,
            message: err.message.clone(),
            action: err.action.clone(),
            resource: err.resource.clone(),
        }
    }

    fn to_app_error(&self) -> AppError {
        let mut out = AppError::new(self.status, self.code, self.message.clone());
        if let Some(ref action) = self.action {
            out = out.with_action(action.clone());
        }
        if let Some(ref resource) = self.resource {
            out = out.with_resource(resource.clone());
        }
        out
    }
}

#[derive(Debug, Clone)]
enum FlightState<T> {
    Pending,
    Done(Result<T, FlightError>),
}

type InFlightMap<T> = Arc<DashMap<String, watch::Receiver<Arc<FlightState<T>>>>>;

struct FlightCleanupGuard<T: Clone> {
    in_flight: InFlightMap<T>,
    key: String,
    tx: watch::Sender<Arc<FlightState<T>>>,
    completed: bool,
}

impl<T: Clone> FlightCleanupGuard<T> {
    fn finish(mut self, result: Result<T, FlightError>) {
        self.completed = true;
        let _ = self.tx.send(Arc::new(FlightState::Done(result)));
        self.in_flight.remove(&self.key);
    }
}

impl<T: Clone> Drop for FlightCleanupGuard<T> {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.tx.send(Arc::new(FlightState::Done(Err(FlightError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: ErrorCode::InternalError,
                message: "Concurrent media generation task cancelled unexpectedly.".to_string(),
                action: None,
                resource: None,
            }))));
            self.in_flight.remove(&self.key);
        }
    }
}

#[derive(Debug)]
struct MediaCacheInner {
    thumbnails_dir: PathBuf,
    storyboards_dir: PathBuf,
    max_disk_bytes: AtomicU64,
    ram_cache: Cache<String, CachedArtifact>,
    in_flight_artifact: InFlightMap<CachedArtifact>,
    in_flight_pair: InFlightMap<(CachedArtifact, CachedArtifact)>,
    written_since_evict: AtomicU64,
    evict_running: AtomicBool,
}

/// 2-tier (L1 `moka` RAM + L2 atomic disk) cache with single-flight coalescing and LRU quota eviction.
#[derive(Debug, Clone)]
pub struct MediaCache {
    inner: Arc<MediaCacheInner>,
}

impl MediaCache {
    pub fn new(cache_dir: &Path, thumbnail_cache_max_mb: u64) -> Self {
        let thumbnails_dir = cache_dir.join("thumbnails");
        let storyboards_dir = thumbnails_dir.join("storyboards");
        let max_disk_bytes = thumbnail_cache_max_mb.saturating_mul(1024 * 1024);
        let ram_cap = max_disk_bytes.clamp(1024 * 1024, 64 * 1024 * 1024);

        let ram_cache = Cache::builder()
            .max_capacity(ram_cap)
            .weigher(|_k: &String, v: &CachedArtifact| v.bytes.len().min(u32::MAX as usize) as u32)
            .time_to_idle(Duration::from_secs(1800))
            .build();

        Self {
            inner: Arc::new(MediaCacheInner {
                thumbnails_dir,
                storyboards_dir,
                max_disk_bytes: AtomicU64::new(max_disk_bytes),
                ram_cache,
                in_flight_artifact: Arc::new(DashMap::new()),
                in_flight_pair: Arc::new(DashMap::new()),
                written_since_evict: AtomicU64::new(0),
                evict_running: AtomicBool::new(false),
            }),
        }
    }

    pub fn thumbnails_dir(&self) -> &Path {
        &self.inner.thumbnails_dir
    }

    pub fn storyboards_dir(&self) -> &Path {
        &self.inner.storyboards_dir
    }

    pub fn max_disk_bytes(&self) -> u64 {
        self.inner.max_disk_bytes.load(Ordering::Relaxed)
    }

    /// Overrides the thumbnail disk quota at runtime (primarily used by quota eviction tests).
    pub fn set_max_disk_bytes(&self, bytes: u64) {
        self.inner.max_disk_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn thumbnail_disk_path(&self, hash: &str, ext: &str) -> PathBuf {
        let prefix = hash.get(..2).unwrap_or("00");
        self.inner
            .thumbnails_dir
            .join(prefix)
            .join(format!("{hash}.{ext}"))
    }

    pub fn storyboard_jpg_path(&self, hash: &str) -> PathBuf {
        self.inner.storyboards_dir.join(format!("{hash}.jpg"))
    }

    pub fn storyboard_vtt_path(&self, hash: &str) -> PathBuf {
        self.inner.storyboards_dir.join(format!("{hash}.vtt"))
    }

    /// Reads an artifact from L1 RAM cache or L2 disk cache (promoting disk hits into L1).
    pub async fn get(
        &self,
        key: &str,
        disk_path: &Path,
        content_type: &'static str,
    ) -> Option<CachedArtifact> {
        if let Some(hit) = self.inner.ram_cache.get(key).await {
            return Some(hit);
        }

        let bytes = tokio::fs::read(disk_path).await.ok()?;
        let artifact = CachedArtifact {
            bytes: Bytes::from(bytes),
            content_type,
        };
        let path_owned = disk_path.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path_owned) {
                let _ = file.set_modified(SystemTime::now());
            }
        })
        .await;

        self.inner
            .ram_cache
            .insert(key.to_string(), artifact.clone())
            .await;
        Some(artifact)
    }

    /// Persists an artifact atomically to L2 disk and inserts it into L1 RAM cache.
    pub async fn put(&self, key: &str, disk_path: &Path, artifact: CachedArtifact) {
        let len = artifact.bytes.len() as u64;
        self.inner
            .ram_cache
            .insert(key.to_string(), artifact.clone())
            .await;

        if write_atomic_file(disk_path, &artifact.bytes).await.is_ok() {
            let quota = self.max_disk_bytes();
            let written = self
                .inner
                .written_since_evict
                .fetch_add(len, Ordering::Relaxed)
                + len;
            let trigger = (quota / 10).max(1024 * 1024);
            if quota > 0 && written >= trigger {
                self.inner.written_since_evict.store(0, Ordering::Relaxed);
                self.spawn_background_eviction();
            }
        }
    }

    /// Single-flight cache lookup/generation for single artifacts (thumbnails).
    pub async fn get_or_generate<F, Fut>(
        &self,
        key: &str,
        disk_path: PathBuf,
        content_type: &'static str,
        work: F,
    ) -> Result<CachedArtifact, AppError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Bytes, AppError>>,
    {
        if let Some(hit) = self.get(key, &disk_path, content_type).await {
            return Ok(hit);
        }

        enum Role {
            Follower(watch::Receiver<Arc<FlightState<CachedArtifact>>>),
            Leader(FlightCleanupGuard<CachedArtifact>),
        }

        let role = match self.inner.in_flight_artifact.entry(key.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(occ) => Role::Follower(occ.get().clone()),
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                let (tx, rx) = watch::channel(Arc::new(FlightState::Pending));
                vac.insert(rx);
                Role::Leader(FlightCleanupGuard {
                    in_flight: self.inner.in_flight_artifact.clone(),
                    key: key.to_string(),
                    tx,
                    completed: false,
                })
            }
        };

        match role {
            Role::Follower(mut rx) => loop {
                {
                    let state = rx.borrow_and_update();
                    if let FlightState::Done(ref res) = **state {
                        return res.clone().map_err(|e| e.to_app_error());
                    }
                }
                if rx.changed().await.is_err() {
                    return Err(AppError::internal(
                        "In-flight thumbnail generation channel closed unexpectedly.",
                    ));
                }
            },
            Role::Leader(guard) => {
                if let Some(hit) = self.get(key, &disk_path, content_type).await {
                    guard.finish(Ok(hit.clone()));
                    return Ok(hit);
                }

                let outcome = work().await;
                match outcome {
                    Ok(bytes) => {
                        let artifact = CachedArtifact {
                            bytes,
                            content_type,
                        };
                        self.put(key, &disk_path, artifact.clone()).await;
                        guard.finish(Ok(artifact.clone()));
                        Ok(artifact)
                    }
                    Err(err) => {
                        guard.finish(Err(FlightError::from_app_error(&err)));
                        Err(err)
                    }
                }
            }
        }
    }

    /// Single-flight cache lookup/generation for paired artifacts (storyboard JPG + VTT).
    #[allow(clippy::too_many_arguments)]
    pub async fn get_or_generate_pair<F, Fut>(
        &self,
        flight_key: &str,
        key_a: &str,
        path_a: PathBuf,
        ct_a: &'static str,
        key_b: &str,
        path_b: PathBuf,
        ct_b: &'static str,
        work: F,
    ) -> Result<(CachedArtifact, CachedArtifact), AppError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(Bytes, Bytes), AppError>>,
    {
        if let (Some(a), Some(b)) = (
            self.get(key_a, &path_a, ct_a).await,
            self.get(key_b, &path_b, ct_b).await,
        ) {
            return Ok((a, b));
        }

        enum Role {
            Follower(watch::Receiver<Arc<FlightState<(CachedArtifact, CachedArtifact)>>>),
            Leader(FlightCleanupGuard<(CachedArtifact, CachedArtifact)>),
        }

        let role = match self.inner.in_flight_pair.entry(flight_key.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(occ) => Role::Follower(occ.get().clone()),
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                let (tx, rx) = watch::channel(Arc::new(FlightState::Pending));
                vac.insert(rx);
                Role::Leader(FlightCleanupGuard {
                    in_flight: self.inner.in_flight_pair.clone(),
                    key: flight_key.to_string(),
                    tx,
                    completed: false,
                })
            }
        };

        match role {
            Role::Follower(mut rx) => loop {
                {
                    let state = rx.borrow_and_update();
                    if let FlightState::Done(ref res) = **state {
                        return res.clone().map_err(|e| e.to_app_error());
                    }
                }
                if rx.changed().await.is_err() {
                    return Err(AppError::internal(
                        "In-flight storyboard generation channel closed unexpectedly.",
                    ));
                }
            },
            Role::Leader(guard) => {
                if let (Some(a), Some(b)) = (
                    self.get(key_a, &path_a, ct_a).await,
                    self.get(key_b, &path_b, ct_b).await,
                ) {
                    let pair = (a, b);
                    guard.finish(Ok(pair.clone()));
                    return Ok(pair);
                }

                match work().await {
                    Ok((bytes_a, bytes_b)) => {
                        let art_a = CachedArtifact {
                            bytes: bytes_a,
                            content_type: ct_a,
                        };
                        let art_b = CachedArtifact {
                            bytes: bytes_b,
                            content_type: ct_b,
                        };
                        self.put(key_a, &path_a, art_a.clone()).await;
                        self.put(key_b, &path_b, art_b.clone()).await;
                        let pair = (art_a, art_b);
                        guard.finish(Ok(pair.clone()));
                        Ok(pair)
                    }
                    Err(err) => {
                        guard.finish(Err(FlightError::from_app_error(&err)));
                        Err(err)
                    }
                }
            }
        }
    }

    /// Spawns background LRU eviction if another eviction pass isn't already running.
    pub fn spawn_background_eviction(&self) {
        if self
            .inner
            .evict_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let cache = self.clone();
        tokio::spawn(async move {
            let _ = cache.evict_disk_cache().await;
            cache.inner.evict_running.store(false, Ordering::Release);
        });
    }

    /// Evicts oldest L2 cache files until total size under `<cache_dir>/thumbnails` respects quota.
    pub async fn evict_disk_cache(&self) -> Result<EvictionStats, AppError> {
        let root = self.inner.thumbnails_dir.clone();
        let quota = self.max_disk_bytes();

        tokio::task::spawn_blocking(move || evict_disk_cache_blocking(&root, quota))
            .await
            .map_err(|err| AppError::internal(format!("Thumbnail eviction task failed: {err}")))
    }
}

/// Computes deterministic SHA-256 hex digest from null-delimited cache key components.
pub fn compute_cache_hash(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            hasher.update([0u8]);
        }
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Checks whether request `If-None-Match` matches the strong ETag hash `"{hash}"`.
pub fn matches_if_none_match(headers: &HeaderMap, etag_hash: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed == "*" {
        return true;
    }
    trimmed.split(',').any(|candidate| {
        let c = candidate
            .trim()
            .trim_start_matches("W/")
            .trim()
            .trim_matches('"');
        c == etag_hash
    })
}

async fn write_atomic_file(path: &Path, data: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp_name = format!(".tmp-{}", Uuid::new_v4().simple());
    let tmp_path = path.with_file_name(tmp_name);
    tokio::fs::write(&tmp_path, data).await?;
    if let Err(err) = tokio::fs::rename(&tmp_path, path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(())
}

fn evict_disk_cache_blocking(root: &Path, quota: u64) -> EvictionStats {
    if !root.exists() {
        return EvictionStats {
            files_removed: 0,
            bytes_freed: 0,
            remaining_bytes: 0,
        };
    }

    struct DiskFile {
        path: PathBuf,
        size: u64,
        mtime: SystemTime,
    }

    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    let mut total_bytes: u64 = 0;

    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".tmp-"))
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                dirs.push(path);
            } else if meta.is_file() {
                let size = meta.len();
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                total_bytes = total_bytes.saturating_add(size);
                files.push(DiskFile { path, size, mtime });
            }
        }
    }

    if total_bytes <= quota {
        return EvictionStats {
            files_removed: 0,
            bytes_freed: 0,
            remaining_bytes: total_bytes,
        };
    }

    files.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));

    let target = (quota.saturating_mul(9)) / 10;
    let mut remaining = total_bytes;
    let mut removed = 0usize;
    let mut freed = 0u64;

    for f in files {
        if remaining <= target {
            break;
        }
        if std::fs::remove_file(&f.path).is_ok() {
            remaining = remaining.saturating_sub(f.size);
            freed = freed.saturating_add(f.size);
            removed += 1;
            if let Some(parent) = f.path.parent()
                && parent != root
            {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }

    EvictionStats {
        files_removed: removed,
        bytes_freed: freed,
        remaining_bytes: remaining,
    }
}
