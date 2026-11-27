pub mod cache;
pub mod classify;
pub mod exif;
pub mod image_thumb;
pub mod range_proxy;
pub mod routes;
pub mod video_thumb;

use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_range_header::parse_range_header;
use moka::future::Cache;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;
use utoipa::{IntoParams, ToSchema};

use crate::config::{CacheConfig, EffectiveProfile, MediaConfig};
use crate::error::{AppError, ErrorCode};
use crate::navigation::NavigationService;
use crate::permissions::probes::{ProbeErrorKind, classify_probe_error};
use crate::permissions::{CapabilityKey, PermissionEngine};
use crate::s3::S3ClientFactory;

pub use cache::{CachedArtifact, EvictionStats, MediaCache, compute_cache_hash};
pub use classify::{MediaKind, SVG_SANDBOX_CSP, ThumbFormat, ThumbSize};
pub use exif::{ExifMetadata, MediaMetadataResponse, VideoMetadataSummary};
pub use range_proxy::{RangeProxy, RangeProxyLease, RangeProxyTarget};

const EXIF_PROBE_RANGE_BYTES: u64 = 512 * 1024;
const THUMB_CACHE_CONTROL: &str = "private, max-age=86400";

/// Query parameters for `GET .../media/thumbnail`.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct MediaThumbnailQuery {
    pub key: String,
    #[serde(default)]
    pub size: Option<ThumbSize>,
}

/// Query parameters for `GET .../media/metadata`.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct MediaMetadataQuery {
    pub key: String,
    #[serde(default)]
    pub include_gps: bool,
}

/// Query parameters for `GET .../media/folder-cover`.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct FolderCoverQuery {
    #[serde(default)]
    pub prefix: Option<String>,
}

/// Single media cover entry used in classic 2x2 Picasa folder collages.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FolderCoverItem {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    pub media_kind: MediaKind,
    pub thumbnail_url: String,
}

/// Response returned by `GET .../media/folder-cover`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FolderCoverResponse {
    pub bucket: String,
    pub prefix: String,
    pub effective_prefix: String,
    pub items: Vec<FolderCoverItem>,
}

/// Lightweight S3 object head summary used across thumbnail, storyboard, metadata, and preview pipelines.
struct HeadSummary {
    size: u64,
    etag: Option<String>,
    content_type: Option<String>,
}

/// Media gallery service handling thumbnails, EXIF, video storyboards, folder covers, and inline previews.
#[derive(Clone)]
pub struct MediaService {
    s3: Arc<S3ClientFactory>,
    permissions: Arc<PermissionEngine>,
    navigation: Arc<NavigationService>,
    cache: MediaCache,
    range_proxy: RangeProxy,
    metadata_cache: Cache<String, MediaMetadataResponse>,
    folder_cover_cache: Cache<(String, u64, String, String), FolderCoverResponse>,
    image_decode_sem: Arc<Semaphore>,
    ffmpeg_sem: Arc<Semaphore>,
    max_image_thumb_bytes: u64,
    ffmpeg_path: String,
    ffprobe_path: String,
}

impl std::fmt::Debug for MediaService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaService")
            .field("max_image_thumb_bytes", &self.max_image_thumb_bytes)
            .field("ffmpeg_path", &self.ffmpeg_path)
            .field("ffprobe_path", &self.ffprobe_path)
            .finish_non_exhaustive()
    }
}

impl MediaService {
    pub fn new(
        s3: Arc<S3ClientFactory>,
        permissions: Arc<PermissionEngine>,
        navigation: Arc<NavigationService>,
        cache_cfg: &CacheConfig,
        media_cfg: &MediaConfig,
    ) -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .max(1);

        Self {
            s3,
            permissions,
            navigation,
            cache: MediaCache::new(&cache_cfg.dir, cache_cfg.thumbnail_cache_max_mb),
            range_proxy: RangeProxy::new(),
            metadata_cache: Cache::builder()
                .max_capacity(2048)
                .time_to_idle(Duration::from_secs(600))
                .build(),
            folder_cover_cache: Cache::builder()
                .max_capacity(512)
                .time_to_live(Duration::from_secs(cache_cfg.index_ttl_secs.max(1)))
                .build(),
            image_decode_sem: Arc::new(Semaphore::new(cpus)),
            ffmpeg_sem: Arc::new(Semaphore::new(media_cfg.ffmpeg_max_concurrency.max(1))),
            max_image_thumb_bytes: media_cfg.max_image_thumb_bytes,
            ffmpeg_path: media_cfg.ffmpeg_path.clone(),
            ffprobe_path: media_cfg.ffprobe_path.clone(),
        }
    }

    pub fn cache(&self) -> &MediaCache {
        &self.cache
    }

    pub fn range_proxy(&self) -> &RangeProxy {
        &self.range_proxy
    }

    pub fn ffmpeg_sem(&self) -> &Arc<Semaphore> {
        &self.ffmpeg_sem
    }

    pub fn ffmpeg_path(&self) -> &str {
        &self.ffmpeg_path
    }

    pub fn ffprobe_path(&self) -> &str {
        &self.ffprobe_path
    }

    /// Serves a cached or freshly generated thumbnail (`sm|md|lg`, WebP/JPEG/sandboxed SVG).
    pub async fn get_thumbnail(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        size: ThumbSize,
        req_headers: &HeaderMap,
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

        let client = self.s3.get_or_build(profile).await?;
        let head = self
            .head_object_checked(profile, &client, bucket, &effective_prefix, &key)
            .await?;

        let kind = classify::classify_media(&key, head.content_type.as_deref());
        if kind != MediaKind::Image && kind != MediaKind::Video {
            return Err(AppError::media_unsupported(format!(
                "Thumbnails are unsupported for media kind '{kind:?}' ({key})."
            )));
        }

        let is_svg = classify::is_svg(&key, head.content_type.as_deref());
        let format = if is_svg {
            ThumbFormat::Svg
        } else {
            classify::negotiate_thumb_format(
                req_headers
                    .get(header::ACCEPT)
                    .and_then(|v| v.to_str().ok()),
            )
        };

        let etag_key = head.etag.clone().unwrap_or_else(|| head.size.to_string());
        let cache_hash = compute_cache_hash(&[
            &profile.stored.id,
            bucket,
            &key,
            &etag_key,
            "thumb",
            size.as_str(),
            format.ext(),
        ]);

        if cache::matches_if_none_match(req_headers, &cache_hash) {
            return Ok(not_modified_response(&cache_hash, true, is_svg));
        }

        let disk_path = self.cache.thumbnail_disk_path(&cache_hash, format.ext());
        let artifact = self
            .cache
            .get_or_generate(&cache_hash, disk_path, format.content_type(), || async {
                self.generate_thumbnail_bytes(
                    profile,
                    &client,
                    bucket,
                    &effective_prefix,
                    &key,
                    &head,
                    kind,
                    is_svg,
                    size,
                    format,
                )
                .await
            })
            .await?;

        Ok(binary_cached_response(
            StatusCode::OK,
            artifact.bytes,
            artifact.content_type,
            &cache_hash,
            true,
            is_svg,
        ))
    }

    /// Returns structured image dimensions + EXIF (GPS gated by `include_gps`) or video stream info.
    pub async fn get_media_metadata(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        include_gps: bool,
        req_headers: &HeaderMap,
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

        let client = self.s3.get_or_build(profile).await?;
        let head = self
            .head_object_checked(profile, &client, bucket, &effective_prefix, &key)
            .await?;

        let etag_key = head.etag.clone().unwrap_or_else(|| head.size.to_string());
        let gps_flag = if include_gps { "gps1" } else { "gps0" };
        let cache_hash = compute_cache_hash(&[
            &profile.stored.id,
            bucket,
            &key,
            &etag_key,
            "metadata",
            gps_flag,
        ]);

        if cache::matches_if_none_match(req_headers, &cache_hash) {
            return Ok(not_modified_response(&cache_hash, false, false));
        }

        let payload = if let Some(cached) = self.metadata_cache.get(&cache_hash).await {
            cached
        } else {
            let built = self
                .compute_media_metadata(
                    profile,
                    &client,
                    bucket,
                    &effective_prefix,
                    &key,
                    &head,
                    include_gps,
                )
                .await?;
            self.metadata_cache
                .insert(cache_hash.clone(), built.clone())
                .await;
            built
        };

        let body = serde_json::to_vec(&payload)
            .map_err(|err| AppError::internal(format!("Failed to serialize metadata: {err}")))?;

        Ok(binary_cached_response(
            StatusCode::OK,
            Bytes::from(body),
            "application/json",
            &cache_hash,
            false,
            false,
        ))
    }

    /// Resolves up to 4 image/video items under a folder prefix for Picasa 2x2 collage covers.
    pub async fn get_folder_cover(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_prefix: Option<&str>,
    ) -> Result<FolderCoverResponse, AppError> {
        let (effective_prefix, _) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                raw_prefix,
                false,
                CapabilityKey::ListObjects,
            )
            .await?;
        self.permissions
            .require_capability(
                profile,
                bucket,
                Some(&effective_prefix),
                false,
                CapabilityKey::ReadObject,
            )
            .await?;

        let cache_key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.clone(),
        );
        if let Some(cached) = self.folder_cover_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let mut candidates: Vec<(String, Option<String>, MediaKind)> = Vec::new();
        if let Some(snapshot) = self
            .navigation
            .get_cached_snapshot(profile, bucket, &effective_prefix)
            .await
        {
            for item in &snapshot.items {
                if item.media_kind == MediaKind::Image || item.media_kind == MediaKind::Video {
                    candidates.push((item.key.clone(), item.etag.clone(), item.media_kind));
                    if candidates.len() >= 4 {
                        break;
                    }
                }
            }
        }

        if candidates.len() < 4 {
            let client = self.s3.get_or_build(profile).await?;
            let mut req = client.list_objects_v2().bucket(bucket).max_keys(40);
            if !effective_prefix.is_empty() {
                req = req.prefix(&effective_prefix);
            }
            let out = match req.send().await {
                Ok(o) => o,
                Err(err) => {
                    return Err(self
                        .map_s3_error(
                            profile,
                            bucket,
                            &effective_prefix,
                            CapabilityKey::ListObjects,
                            "folder_cover",
                            &effective_prefix,
                            &err,
                        )
                        .await);
                }
            };

            let mut direct = Vec::new();
            let mut nested = Vec::new();
            for obj in out.contents() {
                let Some(key) = obj.key() else { continue };
                if key == effective_prefix || key.ends_with('/') {
                    continue;
                }
                let kind = classify::classify_media(key, None);
                if kind != MediaKind::Image && kind != MediaKind::Video {
                    continue;
                }
                if candidates.iter().any(|(existing, _, _)| existing == key) {
                    continue;
                }
                let etag = obj.e_tag().map(|e| e.trim_matches('"').to_string());
                let rel = key.strip_prefix(&effective_prefix).unwrap_or(key);
                if rel.contains('/') {
                    nested.push((key.to_string(), etag, kind));
                } else {
                    direct.push((key.to_string(), etag, kind));
                }
            }

            for item in direct.into_iter().chain(nested) {
                candidates.push(item);
                if candidates.len() >= 4 {
                    break;
                }
            }
        }

        let items = candidates
            .into_iter()
            .take(4)
            .map(|(key, etag, media_kind)| FolderCoverItem {
                thumbnail_url: build_thumbnail_url(&profile.stored.id, bucket, &key, ThumbSize::Sm),
                key,
                etag,
                media_kind,
            })
            .collect();

        let resp = FolderCoverResponse {
            bucket: bucket.to_string(),
            prefix: raw_prefix.unwrap_or_default().to_string(),
            effective_prefix,
            items,
        };
        self.folder_cover_cache
            .insert(cache_key, resp.clone())
            .await;
        Ok(resp)
    }

    /// Serves WebVTT hover timeline cues (`storyboard.vtt`) for a video object.
    pub async fn get_storyboard_vtt(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        req_headers: &HeaderMap,
    ) -> Result<Response, AppError> {
        self.serve_storyboard_asset(profile, bucket, raw_key, req_headers, true)
            .await
    }

    /// Serves the tiled `160x90` JPEG sprite (`storyboard.jpg`) for a video object.
    pub async fn get_storyboard_jpg(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        req_headers: &HeaderMap,
    ) -> Result<Response, AppError> {
        self.serve_storyboard_asset(profile, bucket, raw_key, req_headers, false)
            .await
    }

    /// Streams full-resolution inline media preview with `ETag`, `Range` support, and SVG sandboxing.
    pub async fn preview_media(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        req_headers: &HeaderMap,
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

        let client = self.s3.get_or_build(profile).await?;
        let head = self
            .head_object_checked(profile, &client, bucket, &effective_prefix, &key)
            .await?;

        let etag_hash = head.etag.clone().unwrap_or_else(|| {
            compute_cache_hash(&[&profile.stored.id, bucket, &key, &head.size.to_string()])
        });
        let is_svg = classify::is_svg(&key, head.content_type.as_deref());

        if req_headers.get(header::RANGE).is_none()
            && cache::matches_if_none_match(req_headers, &etag_hash)
        {
            return Ok(not_modified_response(&etag_hash, false, is_svg));
        }

        let range_header_val = req_headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut get_req = client.get_object().bucket(bucket).key(&key);
        let mut is_ranged = false;

        if let Some(range_raw) = range_header_val {
            if head.size == 0 {
                return Err(AppError::s3_invalid_range(
                    "Requested Range is not satisfiable for empty object.",
                ));
            }
            let parsed_ranges = parse_range_header(range_raw).map_err(|_| {
                AppError::s3_invalid_range(format!("Malformed Range header '{range_raw}'."))
            })?;
            let ranges = parsed_ranges.validate(head.size).map_err(|_| {
                AppError::s3_invalid_range(format!(
                    "Range '{range_raw}' is not satisfiable for object size {}.",
                    head.size
                ))
            })?;
            let first = ranges.first().ok_or_else(|| {
                AppError::s3_invalid_range("Range header contained no byte ranges.")
            })?;
            get_req = get_req.range(format!("bytes={}-{}", first.start(), first.end()));
            is_ranged = true;
        }

        let out = match get_req.send().await {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_s3_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::ReadObject,
                        "preview_media",
                        &key,
                        &err,
                    )
                    .await);
            }
        };

        let status = if is_ranged || out.content_range().is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };

        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("inline"),
        );
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(THUMB_CACHE_CONTROL),
        );
        if is_svg {
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(SVG_SANDBOX_CSP),
            );
        }

        let ct = classify::effective_content_type(
            &key,
            out.content_type().or(head.content_type.as_deref()),
        );
        if let Ok(val) = HeaderValue::from_str(&ct) {
            headers.insert(header::CONTENT_TYPE, val);
        }
        if let Ok(val) = HeaderValue::from_str(&format!("\"{}\"", etag_hash.trim_matches('"'))) {
            headers.insert(header::ETAG, val);
        }
        if let Some(len) = out.content_length()
            && let Ok(val) = HeaderValue::from_str(&len.to_string())
        {
            headers.insert(header::CONTENT_LENGTH, val);
        }
        if let Some(cr) = out.content_range()
            && let Ok(val) = HeaderValue::from_str(cr)
        {
            headers.insert(header::CONTENT_RANGE, val);
        }

        let stream = ReaderStream::new(out.body.into_async_read());
        Ok((status, headers, Body::from_stream(stream)).into_response())
    }

    async fn serve_storyboard_asset(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        req_headers: &HeaderMap,
        want_vtt: bool,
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

        let client = self.s3.get_or_build(profile).await?;
        let head = self
            .head_object_checked(profile, &client, bucket, &effective_prefix, &key)
            .await?;

        let kind = classify::classify_media(&key, head.content_type.as_deref());
        if kind != MediaKind::Video {
            return Err(AppError::media_unsupported(format!(
                "Storyboards are supported only for video objects ({key})."
            )));
        }

        let etag_key = head.etag.clone().unwrap_or_else(|| head.size.to_string());
        let base_hash = compute_cache_hash(&[
            &profile.stored.id,
            bucket,
            &key,
            &etag_key,
            "storyboard",
            "v1",
        ]);
        let item_hash = if want_vtt {
            format!("{base_hash}.vtt")
        } else {
            format!("{base_hash}.jpg")
        };

        if cache::matches_if_none_match(req_headers, &item_hash) {
            return Ok(not_modified_response(&item_hash, false, false));
        }

        let jpg_key = format!("sb:jpg:{base_hash}");
        let vtt_key = format!("sb:vtt:{base_hash}");
        let jpg_path = self.cache.storyboard_jpg_path(&base_hash);
        let vtt_path = self.cache.storyboard_vtt_path(&base_hash);
        let flight_key = format!("sb:{base_hash}");

        let (jpg_art, vtt_art) = self
            .cache
            .get_or_generate_pair(
                &flight_key,
                &jpg_key,
                jpg_path,
                "image/jpeg",
                &vtt_key,
                vtt_path,
                "text/vtt; charset=utf-8",
                || async {
                    let lease = self
                        .range_proxy
                        .register(RangeProxyTarget {
                            client: client.clone(),
                            bucket: bucket.to_string(),
                            key: key.clone(),
                            size: head.size,
                            etag: head.etag.clone(),
                            content_type: head.content_type.clone(),
                        })
                        .await?;
                    video_thumb::generate_storyboard(
                        &self.ffmpeg_path,
                        &self.ffprobe_path,
                        lease.url(),
                        &self.ffmpeg_sem,
                    )
                    .await
                },
            )
            .await?;

        let chosen = if want_vtt { vtt_art } else { jpg_art };
        Ok(binary_cached_response(
            StatusCode::OK,
            chosen.bytes,
            chosen.content_type,
            &item_hash,
            false,
            false,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_thumbnail_bytes(
        &self,
        profile: &EffectiveProfile,
        client: &aws_sdk_s3::Client,
        bucket: &str,
        effective_prefix: &str,
        key: &str,
        head: &HeadSummary,
        kind: MediaKind,
        is_svg: bool,
        size: ThumbSize,
        format: ThumbFormat,
    ) -> Result<Bytes, AppError> {
        if kind == MediaKind::Video {
            let lease = self
                .range_proxy
                .register(RangeProxyTarget {
                    client: client.clone(),
                    bucket: bucket.to_string(),
                    key: key.to_string(),
                    size: head.size,
                    etag: head.etag.clone(),
                    content_type: head.content_type.clone(),
                })
                .await?;
            return video_thumb::extract_video_poster(
                &self.ffmpeg_path,
                &self.ffprobe_path,
                lease.url(),
                size,
                format,
                &self.ffmpeg_sem,
            )
            .await;
        }

        if head.size > self.max_image_thumb_bytes {
            return Err(AppError::media_too_large(format!(
                "Image object size ({} bytes) exceeds max_image_thumb_bytes ({} bytes).",
                head.size, self.max_image_thumb_bytes
            )));
        }

        let raw = self
            .fetch_bounded_bytes(
                profile,
                client,
                bucket,
                effective_prefix,
                key,
                None,
                self.max_image_thumb_bytes,
            )
            .await?;

        if is_svg {
            return Ok(classify::safe_svg_thumbnail_bytes(&raw));
        }

        let _permit = self
            .image_decode_sem
            .acquire()
            .await
            .map_err(|_| AppError::internal("Image decode semaphore closed."))?;

        let is_avif = classify::is_avif(key, head.content_type.as_deref());
        let decoded = tokio::task::spawn_blocking(move || {
            image_thumb::generate_image_thumbnail_blocking(&raw, size, format)
        })
        .await
        .map_err(|err| AppError::internal(format!("Thumbnail worker panicked: {err}")))?;

        match decoded {
            Ok(bytes) => Ok(bytes),
            Err(err) if is_avif && err.code == ErrorCode::MediaUnsupported => {
                // AVIF fallback via FFmpeg single-frame decode over loopback Range proxy.
                let lease = self
                    .range_proxy
                    .register(RangeProxyTarget {
                        client: client.clone(),
                        bucket: bucket.to_string(),
                        key: key.to_string(),
                        size: head.size,
                        etag: head.etag.clone(),
                        content_type: head.content_type.clone(),
                    })
                    .await?;
                video_thumb::extract_video_poster(
                    &self.ffmpeg_path,
                    &self.ffprobe_path,
                    lease.url(),
                    size,
                    format,
                    &self.ffmpeg_sem,
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn compute_media_metadata(
        &self,
        profile: &EffectiveProfile,
        client: &aws_sdk_s3::Client,
        bucket: &str,
        effective_prefix: &str,
        key: &str,
        head: &HeadSummary,
        include_gps: bool,
    ) -> Result<MediaMetadataResponse, AppError> {
        let kind = classify::classify_media(key, head.content_type.as_deref());
        let effective_ct = classify::effective_content_type(key, head.content_type.as_deref());

        let mut resp = MediaMetadataResponse {
            bucket: bucket.to_string(),
            key: key.to_string(),
            media_kind: kind,
            size: head.size,
            etag: head.etag.clone(),
            content_type: effective_ct,
            format: classify::extension_lower(key),
            width: None,
            height: None,
            orientation: None,
            exif: None,
            video: None,
        };

        if kind == MediaKind::Image && !classify::is_svg(key, head.content_type.as_deref()) {
            let probe_limit = head.size.min(EXIF_PROBE_RANGE_BYTES);
            let range = (probe_limit > 0 && head.size > EXIF_PROBE_RANGE_BYTES)
                .then(|| format!("bytes=0-{}", probe_limit - 1));

            let sample = self
                .fetch_bounded_bytes(
                    profile,
                    client,
                    bucket,
                    effective_prefix,
                    key,
                    range.as_deref(),
                    self.max_image_thumb_bytes,
                )
                .await;

            if let Ok(bytes) = sample {
                let (orientation, exif_meta) = exif::parse_exif(&bytes, include_gps);
                resp.orientation = orientation;
                resp.exif = exif_meta;
                if let Some((w, h, fmt)) =
                    exif::extract_image_dimensions_and_format(&bytes, orientation)
                {
                    resp.width = Some(w);
                    resp.height = Some(h);
                    resp.format = Some(fmt);
                }
            }
        } else if kind == MediaKind::Video {
            let lease = self
                .range_proxy
                .register(RangeProxyTarget {
                    client: client.clone(),
                    bucket: bucket.to_string(),
                    key: key.to_string(),
                    size: head.size,
                    etag: head.etag.clone(),
                    content_type: head.content_type.clone(),
                })
                .await?;
            let probe =
                video_thumb::probe_video_info(&self.ffprobe_path, lease.url(), &self.ffmpeg_sem)
                    .await?;
            resp.width = probe.width;
            resp.height = probe.height;
            resp.format = probe.format_name.clone().or(resp.format);
            resp.video = Some(VideoMetadataSummary {
                format_name: probe.format_name,
                video_codec: probe.video_codec,
                audio_codec: probe.audio_codec,
                duration_secs: probe.duration_secs,
                fps: probe.fps,
                bitrate_bps: probe.bitrate_bps,
            });
        }

        Ok(resp)
    }

    async fn head_object_checked(
        &self,
        profile: &EffectiveProfile,
        client: &aws_sdk_s3::Client,
        bucket: &str,
        effective_prefix: &str,
        key: &str,
    ) -> Result<HeadSummary, AppError> {
        let out = match client.head_object().bucket(bucket).key(key).send().await {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_s3_error(
                        profile,
                        bucket,
                        effective_prefix,
                        CapabilityKey::ReadObject,
                        "head_object",
                        key,
                        &err,
                    )
                    .await);
            }
        };

        Ok(HeadSummary {
            size: out.content_length().unwrap_or(0).max(0) as u64,
            etag: out.e_tag().map(|e| e.trim_matches('"').to_string()),
            content_type: out.content_type().map(str::to_string),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_bounded_bytes(
        &self,
        profile: &EffectiveProfile,
        client: &aws_sdk_s3::Client,
        bucket: &str,
        effective_prefix: &str,
        key: &str,
        range: Option<&str>,
        max_bytes: u64,
    ) -> Result<Bytes, AppError> {
        let mut req = client.get_object().bucket(bucket).key(key);
        if let Some(r) = range {
            req = req.range(r);
        }
        let out = match req.send().await {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_s3_error(
                        profile,
                        bucket,
                        effective_prefix,
                        CapabilityKey::ReadObject,
                        "get_object",
                        key,
                        &err,
                    )
                    .await);
            }
        };

        read_limited_byte_stream(out.body, max_bytes).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn map_s3_error<E>(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        capability: CapabilityKey,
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
                        capability,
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

async fn read_limited_byte_stream(body: ByteStream, max_bytes: u64) -> Result<Bytes, AppError> {
    let mut reader = body.into_async_read();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 32 * 1024];

    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|err| AppError::s3_unreachable(format!("Failed reading S3 body: {err}")))?;
        if n == 0 {
            break;
        }
        if (buf.len() as u64).saturating_add(n as u64) > max_bytes {
            return Err(AppError::media_too_large(format!(
                "Image stream exceeded max_image_thumb_bytes ({max_bytes} bytes)."
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(Bytes::from(buf))
}

fn build_thumbnail_url(profile_id: &str, bucket: &str, key: &str, size: ThumbSize) -> String {
    let p_enc = utf8_percent_encode(profile_id, NON_ALPHANUMERIC);
    let b_enc = utf8_percent_encode(bucket, NON_ALPHANUMERIC);
    let k_enc = utf8_percent_encode(key, NON_ALPHANUMERIC);
    format!(
        "/api/v1/profiles/{p_enc}/buckets/{b_enc}/media/thumbnail?key={k_enc}&size={}",
        size.as_str()
    )
}

fn binary_cached_response(
    status: StatusCode,
    bytes: Bytes,
    content_type: &str,
    etag_hash: &str,
    vary_accept: bool,
    svg_sandbox: bool,
) -> Response {
    let mut headers = common_cached_headers(etag_hash, vary_accept, svg_sandbox);
    if let Ok(val) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, val);
    }
    if let Ok(val) = HeaderValue::from_str(&bytes.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    (status, headers, Body::from(bytes)).into_response()
}

fn not_modified_response(etag_hash: &str, vary_accept: bool, svg_sandbox: bool) -> Response {
    let headers = common_cached_headers(etag_hash, vary_accept, svg_sandbox);
    (StatusCode::NOT_MODIFIED, headers, Body::empty()).into_response()
}

fn common_cached_headers(etag_hash: &str, vary_accept: bool, svg_sandbox: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(val) = HeaderValue::from_str(&format!("\"{etag_hash}\"")) {
        headers.insert(header::ETAG, val);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(THUMB_CACHE_CONTROL),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if vary_accept {
        headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    }
    if svg_sandbox {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(SVG_SANDBOX_CSP),
        );
    }
    headers
}
