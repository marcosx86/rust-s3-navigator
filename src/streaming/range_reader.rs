use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, NaiveDateTime, Utc};
use dashmap::DashSet;
use futures_core::Stream;
use http_range_header::parse_range_header;
use moka::future::Cache;
use tokio::sync::{Semaphore, mpsc};

use crate::config::{CacheConfig, EffectiveProfile};
use crate::error::AppError;
use crate::media::classify::effective_content_type;
use crate::permissions::probes::{ProbeErrorKind, classify_probe_error};
use crate::permissions::{CapabilityKey, PermissionEngine};
use crate::s3::S3ClientFactory;

/// Cached S3 `HeadObject` summary used by Range streaming and FFmpeg Range proxy paths.
#[derive(Debug, Clone)]
pub struct StreamObjectMeta {
    pub size: u64,
    pub etag: String,
    pub last_modified: Option<DateTime<Utc>>,
    pub content_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ChunkKey {
    profile_id: String,
    bucket: String,
    key: String,
    etag: String,
    chunk_index: u64,
}

struct PrefetchFlightGuard {
    in_flight: Arc<DashSet<ChunkKey>>,
    key: ChunkKey,
}

impl Drop for PrefetchFlightGuard {
    fn drop(&mut self) {
        self.in_flight.remove(&self.key);
    }
}

struct ChannelByteStream {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

impl Stream for ChannelByteStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Aligned fixed-size chunk reader with bounded RAM cache and lookahead prefetching over S3 `GetObject(Range)`.
#[derive(Clone)]
pub struct ReadAheadRangeReader {
    s3: Arc<S3ClientFactory>,
    permissions: Arc<PermissionEngine>,
    chunk_bytes: usize,
    prefetch_chunks: usize,
    chunk_cache: Cache<ChunkKey, Bytes>,
    head_cache: Cache<(String, u64, String, String), StreamObjectMeta>,
    in_flight_prefetch: Arc<DashSet<ChunkKey>>,
    prefetch_sem: Arc<Semaphore>,
}

impl std::fmt::Debug for ReadAheadRangeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadAheadRangeReader")
            .field("chunk_bytes", &self.chunk_bytes)
            .field("prefetch_chunks", &self.prefetch_chunks)
            .finish_non_exhaustive()
    }
}

impl ReadAheadRangeReader {
    pub fn new(
        s3: Arc<S3ClientFactory>,
        permissions: Arc<PermissionEngine>,
        cache_cfg: &CacheConfig,
    ) -> Self {
        let chunk_bytes = cache_cfg.stream_chunk_bytes.max(64 * 1024);
        let cache_cap = cache_cfg
            .stream_cache_max_mb
            .saturating_mul(1024 * 1024)
            .max(1024 * 1024);

        let chunk_cache = Cache::builder()
            .max_capacity(cache_cap)
            .weigher(|_k: &ChunkKey, v: &Bytes| v.len().min(u32::MAX as usize) as u32)
            .time_to_idle(Duration::from_secs(300))
            .build();

        let head_cache = Cache::builder()
            .max_capacity(1024)
            .time_to_live(Duration::from_secs(30))
            .build();

        Self {
            s3,
            permissions,
            chunk_bytes,
            prefetch_chunks: cache_cfg.stream_prefetch_chunks,
            chunk_cache,
            head_cache,
            in_flight_prefetch: Arc::new(DashSet::new()),
            prefetch_sem: Arc::new(Semaphore::new(8)),
        }
    }

    pub fn chunk_bytes(&self) -> usize {
        self.chunk_bytes
    }

    /// Loads or retrieves cached object metadata via `HeadObject`.
    pub async fn head_object_cached(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        key: &str,
    ) -> Result<StreamObjectMeta, AppError> {
        let cache_key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            key.to_string(),
        );

        let reader = self.clone();
        let profile_owned = profile.clone();
        let bucket_owned = bucket.to_string();
        let prefix_owned = effective_prefix.to_string();
        let key_owned = key.to_string();

        self.head_cache
            .try_get_with(cache_key, async move {
                let client = reader.s3.get_or_build(&profile_owned).await?;
                let out = match client
                    .head_object()
                    .bucket(&bucket_owned)
                    .key(&key_owned)
                    .send()
                    .await
                {
                    Ok(o) => o,
                    Err(err) => {
                        return Err(reader
                            .map_s3_error(
                                &profile_owned,
                                &bucket_owned,
                                &prefix_owned,
                                "head_object",
                                &key_owned,
                                &err,
                            )
                            .await);
                    }
                };

                let size = out.content_length().unwrap_or(0).max(0) as u64;
                let etag = out
                    .e_tag()
                    .map(|e| e.trim_matches('"').to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| size.to_string());
                let last_modified = out
                    .last_modified()
                    .and_then(|dt| DateTime::from_timestamp(dt.secs(), dt.subsec_nanos()));
                let content_type = effective_content_type(&key_owned, out.content_type());

                Ok(StreamObjectMeta {
                    size,
                    etag,
                    last_modified,
                    content_type,
                })
            })
            .await
            .map_err(|err| clone_app_error(&err))
    }

    /// Serves progressive direct `GET` / `HEAD` streaming with `206`, `416`, `If-Range`, and read-ahead chunking.
    pub async fn stream_video_response(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        req_headers: &HeaderMap,
        is_head: bool,
    ) -> Result<Response, AppError> {
        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::ReadObject,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let meta = self
            .head_object_cached(profile, bucket, &effective_prefix, &key)
            .await?;

        let strong_etag = format!("\"{}\"", meta.etag.trim_matches('"'));
        let last_mod_http = meta
            .last_modified
            .map(|dt| dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string());

        let range_hdr = req_headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let apply_range = match range_hdr {
            Some(_) => if_range_matches(req_headers, &strong_etag, meta.last_modified),
            None => false,
        };

        let mut slice_range: Option<(u64, u64)> = None;
        if apply_range && let Some(raw_range) = range_hdr {
            if meta.size == 0 {
                return Ok(unsatisfiable_range_response(
                    0,
                    &strong_etag,
                    last_mod_http.as_deref(),
                ));
            }
            let Ok(parsed) = parse_range_header(raw_range) else {
                return Ok(unsatisfiable_range_response(
                    meta.size,
                    &strong_etag,
                    last_mod_http.as_deref(),
                ));
            };
            let Ok(validated) = parsed.validate(meta.size) else {
                return Ok(unsatisfiable_range_response(
                    meta.size,
                    &strong_etag,
                    last_mod_http.as_deref(),
                ));
            };
            if validated.len() == 1
                && let Some(first) = validated.first()
            {
                slice_range = Some((*first.start(), *first.end()));
            }
        }

        let (status, start, end, content_len) = match slice_range {
            Some((s, e)) => (
                StatusCode::PARTIAL_CONTENT,
                s,
                e,
                e.saturating_sub(s).saturating_add(1),
            ),
            None => {
                if meta.size == 0 {
                    (StatusCode::OK, 0, 0, 0)
                } else {
                    (StatusCode::OK, 0, meta.size - 1, meta.size)
                }
            }
        };

        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if let Ok(val) = HeaderValue::from_str(&meta.content_type) {
            headers.insert(header::CONTENT_TYPE, val);
        }
        if let Ok(val) = HeaderValue::from_str(&strong_etag) {
            headers.insert(header::ETAG, val);
        }
        if let Some(ref lm) = last_mod_http
            && let Ok(val) = HeaderValue::from_str(lm)
        {
            headers.insert(header::LAST_MODIFIED, val);
        }
        if let Ok(val) = HeaderValue::from_str(&content_len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, val);
        }
        if status == StatusCode::PARTIAL_CONTENT
            && let Ok(val) = HeaderValue::from_str(&format!("bytes {start}-{end}/{}", meta.size))
        {
            headers.insert(header::CONTENT_RANGE, val);
        }

        if is_head || meta.size == 0 || content_len == 0 {
            return Ok((status, headers, Body::empty()).into_response());
        }

        let reader = self.clone();
        let profile_owned = profile.clone();
        let bucket_owned = bucket.to_string();
        let prefix_owned = effective_prefix.clone();
        let key_owned = key.clone();
        let meta_owned = meta.clone();

        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
        tokio::spawn(async move {
            reader
                .pump_range_to_channel(
                    profile_owned,
                    bucket_owned,
                    prefix_owned,
                    key_owned,
                    meta_owned,
                    start,
                    end,
                    tx,
                )
                .await;
        });

        let body = Body::from_stream(ChannelByteStream { rx });
        Ok((status, headers, body).into_response())
    }

    #[allow(clippy::too_many_arguments)]
    async fn pump_range_to_channel(
        &self,
        profile: EffectiveProfile,
        bucket: String,
        effective_prefix: String,
        key: String,
        meta: StreamObjectMeta,
        start: u64,
        end: u64,
        tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    ) {
        let chunk_sz = self.chunk_bytes as u64;
        let first_chunk = start / chunk_sz;
        let last_chunk = end / chunk_sz;

        for chunk_idx in first_chunk..=last_chunk {
            if tx.is_closed() {
                break;
            }
            self.schedule_prefetch(&profile, &bucket, &effective_prefix, &key, &meta, chunk_idx);

            let chunk = match self
                .fetch_chunk(&profile, &bucket, &effective_prefix, &key, &meta, chunk_idx)
                .await
            {
                Ok(c) => c,
                Err(err) => {
                    let _ = tx
                        .send(Err(std::io::Error::other(err.message.clone())))
                        .await;
                    return;
                }
            };

            let chunk_start = chunk_idx * chunk_sz;
            let slice_start = if chunk_idx == first_chunk {
                (start - chunk_start) as usize
            } else {
                0
            };
            let slice_end_excl = if chunk_idx == last_chunk {
                ((end - chunk_start) + 1) as usize
            } else {
                chunk.len()
            };

            if slice_start < slice_end_excl && slice_end_excl <= chunk.len() {
                let sub = chunk.slice(slice_start..slice_end_excl);
                if tx.send(Ok(sub)).await.is_err() {
                    return;
                }
            }
        }
    }

    async fn fetch_chunk(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        key: &str,
        meta: &StreamObjectMeta,
        chunk_index: u64,
    ) -> Result<Bytes, AppError> {
        let chunk_sz = self.chunk_bytes as u64;
        let chunk_start = chunk_index.saturating_mul(chunk_sz);
        if chunk_start >= meta.size {
            return Ok(Bytes::new());
        }
        let chunk_end = chunk_start
            .saturating_add(chunk_sz)
            .saturating_sub(1)
            .min(meta.size - 1);

        let cache_key = ChunkKey {
            profile_id: profile.stored.id.clone(),
            bucket: bucket.to_string(),
            key: key.to_string(),
            etag: meta.etag.clone(),
            chunk_index,
        };

        let reader = self.clone();
        let profile_owned = profile.clone();
        let bucket_owned = bucket.to_string();
        let prefix_owned = effective_prefix.to_string();
        let key_owned = key.to_string();

        self.chunk_cache
            .try_get_with(cache_key, async move {
                let client = reader.s3.get_or_build(&profile_owned).await?;
                let out = match client
                    .get_object()
                    .bucket(&bucket_owned)
                    .key(&key_owned)
                    .range(format!("bytes={chunk_start}-{chunk_end}"))
                    .send()
                    .await
                {
                    Ok(o) => o,
                    Err(err) => {
                        return Err(reader
                            .map_s3_error(
                                &profile_owned,
                                &bucket_owned,
                                &prefix_owned,
                                "stream_video_chunk",
                                &key_owned,
                                &err,
                            )
                            .await);
                    }
                };

                let aggregated = out.body.collect().await.map_err(|err| {
                    AppError::s3_unreachable(format!("Failed reading S3 video chunk: {err}"))
                })?;
                Ok(aggregated.into_bytes())
            })
            .await
            .map_err(|err| clone_app_error(&err))
    }

    fn schedule_prefetch(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        key: &str,
        meta: &StreamObjectMeta,
        current_chunk: u64,
    ) {
        if self.prefetch_chunks == 0 || meta.size == 0 {
            return;
        }
        let chunk_sz = self.chunk_bytes as u64;
        let total_chunks = meta.size.div_ceil(chunk_sz);
        let max_idx = (current_chunk + self.prefetch_chunks as u64).min(total_chunks - 1);

        for next_idx in (current_chunk + 1)..=max_idx {
            let key_struct = ChunkKey {
                profile_id: profile.stored.id.clone(),
                bucket: bucket.to_string(),
                key: key.to_string(),
                etag: meta.etag.clone(),
                chunk_index: next_idx,
            };
            if self.chunk_cache.contains_key(&key_struct) {
                continue;
            }
            if !self.in_flight_prefetch.insert(key_struct.clone()) {
                continue;
            }

            let reader = self.clone();
            let profile_owned = profile.clone();
            let bucket_owned = bucket.to_string();
            let prefix_owned = effective_prefix.to_string();
            let key_owned = key.to_string();
            let meta_owned = meta.clone();

            tokio::spawn(async move {
                let _guard = PrefetchFlightGuard {
                    in_flight: reader.in_flight_prefetch.clone(),
                    key: key_struct,
                };
                let Ok(_permit) = reader.prefetch_sem.clone().acquire_owned().await else {
                    return;
                };
                let _ = reader
                    .fetch_chunk(
                        &profile_owned,
                        &bucket_owned,
                        &prefix_owned,
                        &key_owned,
                        &meta_owned,
                        next_idx,
                    )
                    .await;
            });
        }
    }

    async fn map_s3_error<E>(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        action_name: &str,
        key: &str,
        err: &aws_sdk_s3::error::SdkError<E>,
    ) -> AppError
    where
        E: aws_smithy_types::error::metadata::ProvideErrorMetadata + std::fmt::Debug,
    {
        match classify_probe_error(err) {
            ProbeErrorKind::Denied(code) => {
                let msg = format!("S3 denied {action_name} on s3://{bucket}/{key} ({code}).");
                self.permissions
                    .record_observed_denial(
                        profile,
                        bucket,
                        effective_prefix,
                        CapabilityKey::ReadObject,
                        msg.clone(),
                    )
                    .await;
                AppError::s3_access_denied(action_name, format!("s3://{bucket}/{key}"), msg)
            }
            ProbeErrorKind::NotFound(code) => AppError::s3_not_found(
                format!("s3://{bucket}/{key}"),
                format!("Object '{key}' not found in bucket '{bucket}' ({code})."),
            ),
            ProbeErrorKind::Unsupported(code) => AppError::validation(format!(
                "S3 operation '{action_name}' unsupported ({code})."
            )),
            ProbeErrorKind::Transient(msg) => {
                if msg.contains("timed out") {
                    AppError::s3_timeout(msg)
                } else {
                    AppError::s3_unreachable(msg)
                }
            }
        }
    }
}

fn if_range_matches(
    headers: &HeaderMap,
    strong_etag: &str,
    last_modified: Option<DateTime<Utc>>,
) -> bool {
    let Some(raw) = headers
        .get(header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };

    if raw.starts_with('"') {
        return raw == strong_etag;
    }
    if raw.starts_with("W/") {
        return false;
    }

    let Some(lm) = last_modified else {
        return false;
    };
    let Some(parsed_dt) = parse_http_date(raw) else {
        return false;
    };
    parsed_dt.timestamp() == lm.timestamp()
}

fn parse_http_date(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%a, %d %b %Y %H:%M:%S GMT") {
        return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    None
}

fn unsatisfiable_range_response(
    total_size: u64,
    strong_etag: &str,
    last_modified: Option<&str>,
) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total_size}")) {
        headers.insert(header::CONTENT_RANGE, val);
    }
    if let Ok(val) = HeaderValue::from_str(strong_etag) {
        headers.insert(header::ETAG, val);
    }
    if let Some(lm) = last_modified
        && let Ok(val) = HeaderValue::from_str(lm)
    {
        headers.insert(header::LAST_MODIFIED, val);
    }
    let err = AppError::s3_invalid_range(format!(
        "Requested byte range is not satisfiable for object size {total_size}."
    ));
    let envelope = err.to_envelope(String::new());
    (StatusCode::RANGE_NOT_SATISFIABLE, headers, Json(envelope)).into_response()
}

fn clone_app_error(err: &AppError) -> AppError {
    let mut out = AppError::new(err.status, err.code, err.message.clone());
    if let Some(ref action) = err.action {
        out = out.with_action(action.clone());
    }
    if let Some(ref resource) = err.resource {
        out = out.with_resource(resource.clone());
    }
    if let Some(ref details) = err.details {
        out = out.with_details(details.clone());
    }
    out
}
