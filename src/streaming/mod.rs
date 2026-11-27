pub mod hls;
pub mod range_reader;
pub mod routes;
pub mod subtitles;
pub mod tracks;

use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use moka::future::Cache;
use tokio::sync::Semaphore;

use crate::config::{CacheConfig, EffectiveProfile, MediaConfig};
use crate::error::AppError;
use crate::media::range_proxy::{RangeProxy, RangeProxyTarget};
use crate::navigation::NavigationService;
use crate::permissions::probes::{ProbeErrorKind, classify_probe_error};
use crate::permissions::{CapabilityKey, PermissionEngine};
use crate::s3::S3ClientFactory;

pub use hls::{
    CreateHlsSessionRequest, HlsAudioTrackSummary, HlsQuality, HlsSessionManager, HlsSessionMode,
    HlsSessionResponse, HlsSessionStatus, HlsVideoRenditionSummary,
};
pub use range_reader::{ReadAheadRangeReader, StreamObjectMeta};
pub use subtitles::SubtitleCache;
pub use tracks::{
    AudioStreamInfo, BrowserNativeSupport, ChapterInfo, ContainerInfo, PlaybackMode,
    PlaybackRecommendation, SubtitleSource, SubtitleTrackInfo, VideoStreamInfo, VideoTracksReport,
};

/// Top-level video streaming coordinator covering progressive Range playback, track inspection, subtitles, and HLS.
#[derive(Clone)]
pub struct StreamingService {
    s3: Arc<S3ClientFactory>,
    permissions: Arc<PermissionEngine>,
    navigation: Arc<NavigationService>,
    range_proxy: RangeProxy,
    ffmpeg_sem: Arc<Semaphore>,
    ffmpeg_path: String,
    ffprobe_path: String,
    transcode_enabled: bool,
    range_reader: ReadAheadRangeReader,
    tracks_cache: Cache<String, VideoTracksReport>,
    subtitle_cache: SubtitleCache,
    hls_manager: HlsSessionManager,
}

impl std::fmt::Debug for StreamingService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingService")
            .field("transcode_enabled", &self.transcode_enabled)
            .finish_non_exhaustive()
    }
}

impl StreamingService {
    pub fn new(
        s3: Arc<S3ClientFactory>,
        permissions: Arc<PermissionEngine>,
        navigation: Arc<NavigationService>,
        range_proxy: RangeProxy,
        ffmpeg_sem: Arc<Semaphore>,
        cache_cfg: &CacheConfig,
        media_cfg: &MediaConfig,
    ) -> Self {
        let range_reader = ReadAheadRangeReader::new(s3.clone(), permissions.clone(), cache_cfg);
        let tracks_cache = Cache::builder()
            .max_capacity(1024)
            .time_to_idle(Duration::from_secs(600))
            .build();
        let hls_manager = HlsSessionManager::new(
            &cache_cfg.dir,
            media_cfg.ffmpeg_path.clone(),
            ffmpeg_sem.clone(),
            media_cfg.transcode_enabled,
            cache_cfg.remux_cache_max_mb,
            cache_cfg.remux_session_ttl_secs,
        );

        Self {
            s3,
            permissions,
            navigation,
            range_proxy,
            ffmpeg_sem,
            ffmpeg_path: media_cfg.ffmpeg_path.clone(),
            ffprobe_path: media_cfg.ffprobe_path.clone(),
            transcode_enabled: media_cfg.transcode_enabled,
            range_reader,
            tracks_cache,
            subtitle_cache: SubtitleCache::new(),
            hls_manager,
        }
    }

    pub fn hls_manager(&self) -> &HlsSessionManager {
        &self.hls_manager
    }

    /// Starts the background HLS session idle & disk-quota reaper.
    pub fn start_reaper(&self) {
        self.hls_manager.start_reaper();
    }

    /// Progressive HTTP `206` / `416` / `If-Range` streaming backed by the S3 read-ahead chunk ring buffer.
    pub async fn stream_video(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        key: &str,
        req_headers: &HeaderMap,
        is_head: bool,
    ) -> Result<Response, AppError> {
        self.range_reader
            .stream_video_response(profile, bucket, key, req_headers, is_head)
            .await
    }

    /// Inspects video/audio/subtitle streams, chapters, sibling sidecars, and playback recommendation.
    pub async fn get_video_tracks(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
    ) -> Result<VideoTracksReport, AppError> {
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
            .range_reader
            .head_object_cached(profile, bucket, &effective_prefix, &key)
            .await?;

        let cache_key = format!(
            "{}:{}:{bucket}:{key}:{}:tc={}",
            profile.stored.id, profile.revision, meta.etag, self.transcode_enabled
        );
        if let Some(cached) = self.tracks_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let client = self.s3.get_or_build(profile).await?;
        let lease = self
            .range_proxy
            .register(RangeProxyTarget {
                client,
                bucket: bucket.to_string(),
                key: key.clone(),
                size: meta.size,
                etag: Some(meta.etag.clone()),
                content_type: Some(meta.content_type.clone()),
            })
            .await?;

        let report = tracks::inspect_video_tracks(
            &self.s3,
            &self.navigation,
            &self.ffmpeg_sem,
            &self.ffprobe_path,
            self.transcode_enabled,
            profile,
            bucket,
            &key,
            &meta.etag,
            meta.size,
            lease.url(),
        )
        .await?;

        self.tracks_cache.insert(cache_key, report.clone()).await;
        Ok(report)
    }

    /// Serves normalized WebVTT subtitles for sidecar `.vtt`, sidecar `.srt`, or embedded text streams.
    pub async fn get_subtitle_vtt(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        track_file: &str,
        req_headers: &HeaderMap,
    ) -> Result<Response, AppError> {
        let track_id = track_file.strip_suffix(".vtt").ok_or_else(|| {
            AppError::validation("Subtitle endpoint requires a '.vtt' track suffix.")
        })?;

        let tracks = self.get_video_tracks(profile, bucket, raw_key).await?;
        let selected = tracks
            .subtitle_tracks
            .iter()
            .find(|t| t.id == track_id)
            .cloned()
            .ok_or_else(|| {
                AppError::s3_not_found(
                    format!("s3://{bucket}/{}:subtitle:{track_id}", tracks.key),
                    format!("Subtitle track '{track_id}' was not found."),
                )
            })?;

        if !selected.extractable {
            return Err(AppError::media_unsupported(format!(
                "Subtitle track '{}' ({}) is bitmap-based and cannot be converted to WebVTT.",
                selected.label, selected.format
            )));
        }

        match selected.source {
            SubtitleSource::Sidecar => {
                let sc_key = selected.sidecar_key.ok_or_else(|| {
                    AppError::internal("Sidecar subtitle entry missing S3 object key.")
                })?;
                let (effective_prefix, norm_sc_key_opt) = self
                    .permissions
                    .require_capability(
                        profile,
                        bucket,
                        Some(&sc_key),
                        true,
                        CapabilityKey::ReadObject,
                    )
                    .await?;
                let norm_sc_key = norm_sc_key_opt
                    .ok_or_else(|| AppError::validation("Sidecar subtitle key is required."))?;

                let meta = self
                    .range_reader
                    .head_object_cached(profile, bucket, &effective_prefix, &norm_sc_key)
                    .await?;
                if meta.size > subtitles::MAX_SIDECAR_SUBTITLE_BYTES {
                    return Err(AppError::media_too_large(format!(
                        "Sidecar subtitle '{}' ({} bytes) exceeds 10 MiB limit.",
                        norm_sc_key, meta.size
                    )));
                }

                let cache_hash = subtitles::subtitle_cache_key(
                    &profile.stored.id,
                    bucket,
                    &norm_sc_key,
                    &meta.etag,
                    track_id,
                );
                if crate::media::cache::matches_if_none_match(req_headers, &cache_hash) {
                    return Ok(subtitles::webvtt_http_response(
                        req_headers,
                        &cache_hash,
                        None,
                    ));
                }

                if let Some(cached) = self.subtitle_cache.get(&cache_hash).await {
                    return Ok(subtitles::webvtt_http_response(
                        req_headers,
                        &cache_hash,
                        Some(cached),
                    ));
                }

                let client = self.s3.get_or_build(profile).await?;
                let out = match client
                    .get_object()
                    .bucket(bucket)
                    .key(&norm_sc_key)
                    .send()
                    .await
                {
                    Ok(o) => o,
                    Err(err) => {
                        return Err(self
                            .map_s3_error(
                                profile,
                                bucket,
                                &effective_prefix,
                                "get_subtitle_sidecar",
                                &norm_sc_key,
                                &err,
                            )
                            .await);
                    }
                };

                let raw_bytes = subtitles::read_bounded_subtitle_stream(out.body).await?;
                let normalized = if selected.format.eq_ignore_ascii_case("srt") {
                    let raw_text = std::str::from_utf8(&raw_bytes).map_err(|_| {
                        AppError::media_unsupported("Sidecar .srt file is not valid UTF-8.")
                    })?;
                    bytes::Bytes::from(subtitles::convert_srt_to_webvtt(raw_text).into_bytes())
                } else {
                    subtitles::normalize_vtt_bytes(&raw_bytes)?
                };

                self.subtitle_cache
                    .insert(cache_hash.clone(), normalized.clone())
                    .await;
                Ok(subtitles::webvtt_http_response(
                    req_headers,
                    &cache_hash,
                    Some(normalized),
                ))
            }
            SubtitleSource::Embedded => {
                let stream_idx = selected.stream_index.ok_or_else(|| {
                    AppError::internal("Embedded subtitle track missing stream_index.")
                })?;
                let cache_hash = subtitles::subtitle_cache_key(
                    &profile.stored.id,
                    bucket,
                    &tracks.key,
                    &tracks.etag,
                    track_id,
                );
                if crate::media::cache::matches_if_none_match(req_headers, &cache_hash) {
                    return Ok(subtitles::webvtt_http_response(
                        req_headers,
                        &cache_hash,
                        None,
                    ));
                }

                if let Some(cached) = self.subtitle_cache.get(&cache_hash).await {
                    return Ok(subtitles::webvtt_http_response(
                        req_headers,
                        &cache_hash,
                        Some(cached),
                    ));
                }

                let client = self.s3.get_or_build(profile).await?;
                let lease = self
                    .range_proxy
                    .register(RangeProxyTarget {
                        client,
                        bucket: bucket.to_string(),
                        key: tracks.key.clone(),
                        size: tracks.container.size_bytes,
                        etag: Some(tracks.etag.clone()),
                        content_type: None,
                    })
                    .await?;

                let vtt_bytes = subtitles::extract_embedded_webvtt(
                    &self.ffmpeg_path,
                    lease.url(),
                    stream_idx,
                    &self.ffmpeg_sem,
                )
                .await?;

                self.subtitle_cache
                    .insert(cache_hash.clone(), vtt_bytes.clone())
                    .await;
                Ok(subtitles::webvtt_http_response(
                    req_headers,
                    &cache_hash,
                    Some(vtt_bytes),
                ))
            }
        }
    }

    /// Creates or reuses an active HLS v7 (`fMP4`/CMAF) streaming session.
    pub async fn create_hls_session(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        req: &CreateHlsSessionRequest,
    ) -> Result<(StatusCode, HlsSessionResponse), AppError> {
        let (_, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(&req.key),
                true,
                CapabilityKey::ReadObject,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let tracks = self.get_video_tracks(profile, bucket, &key).await?;
        let client = self.s3.get_or_build(profile).await?;

        self.hls_manager
            .create_or_reuse_session(&profile.stored.id, bucket, &key, &tracks, req, async || {
                self.range_proxy
                    .register(RangeProxyTarget {
                        client,
                        bucket: bucket.to_string(),
                        key: key.clone(),
                        size: tracks.container.size_bytes,
                        etag: Some(tracks.etag.clone()),
                        content_type: None,
                    })
                    .await
            })
            .await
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
