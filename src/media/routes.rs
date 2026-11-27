use axum::{
    Json,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::Response,
};

use crate::AppState;
use crate::error::{AppError, ErrorEnvelope};
use crate::media::classify::ThumbSize;
use crate::media::exif::MediaMetadataResponse;
use crate::media::{
    FolderCoverQuery, FolderCoverResponse, MediaMetadataQuery, MediaThumbnailQuery,
};
use crate::navigation::KeyQuery;

/// Generate or retrieve a cached WebP/JPEG thumbnail (with EXIF orientation baked) for an image or video (`?key=...&size=sm|md|lg`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/thumbnail",
    tag = "media",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        MediaThumbnailQuery
    ),
    responses(
        (status = 200, description = "Generated or cached media thumbnail (image/webp, image/jpeg, or sandboxed SVG)"),
        (status = 304, description = "Thumbnail unchanged (If-None-Match matched)"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Object not found", body = ErrorEnvelope),
        (status = 413, description = "Image exceeds max_image_thumb_bytes ceiling", body = ErrorEnvelope),
        (status = 415, description = "Media type unsupported for thumbnails", body = ErrorEnvelope)
    )
)]
pub async fn get_media_thumbnail(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<MediaThumbnailQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .media
        .get_thumbnail(
            &profile,
            &bucket,
            &query.key,
            query.size.unwrap_or(ThumbSize::Md),
            &headers,
        )
        .await
}

/// Extract structured media dimensions, video probe info, and camera EXIF metadata (`?key=...&include_gps=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/metadata",
    tag = "media",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        MediaMetadataQuery
    ),
    responses(
        (status = 200, description = "Structured image/video metadata", body = MediaMetadataResponse),
        (status = 304, description = "Metadata unchanged (If-None-Match matched)"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Object not found", body = ErrorEnvelope)
    )
)]
pub async fn get_media_metadata(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<MediaMetadataQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .media
        .get_media_metadata(&profile, &bucket, &query.key, query.include_gps, &headers)
        .await
}

/// Resolve up to 4 image/video items for rendering a classic Google Picasa 2x2 folder collage cover (`?prefix=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/folder-cover",
    tag = "media",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        FolderCoverQuery
    ),
    responses(
        (status = 200, description = "Up to 4 media cover thumbnails under prefix", body = FolderCoverResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn get_folder_cover(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<FolderCoverQuery>,
) -> Result<Json<FolderCoverResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .media
            .get_folder_cover(&profile, &bucket, query.prefix.as_deref())
            .await?,
    ))
}

/// Generate or retrieve WebVTT hover timeline storyboard cue sheet (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/storyboard.vtt",
    tag = "media",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "WebVTT storyboard cue sheet with #xywh= sprite coordinates"),
        (status = 304, description = "Storyboard VTT unchanged"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Object not found", body = ErrorEnvelope),
        (status = 415, description = "Object is not a supported video", body = ErrorEnvelope)
    )
)]
pub async fn get_storyboard_vtt(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .media
        .get_storyboard_vtt(&profile, &bucket, &query.key, &headers)
        .await
}

/// Generate or retrieve tiled JPEG hover timeline storyboard sprite (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/storyboard.jpg",
    tag = "media",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "JPEG tiled storyboard sprite sheet"),
        (status = 304, description = "Storyboard JPEG unchanged"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Object not found", body = ErrorEnvelope),
        (status = 415, description = "Object is not a supported video", body = ErrorEnvelope)
    )
)]
pub async fn get_storyboard_jpg(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .media
        .get_storyboard_jpg(&profile, &bucket, &query.key, &headers)
        .await
}

/// Stream full-resolution image or audio preview inline with ETag caching, Range support, and SVG sandboxing (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/preview",
    tag = "media",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "Inline media preview stream"),
        (status = 206, description = "Partial inline media preview stream"),
        (status = 304, description = "Preview unchanged"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Object not found", body = ErrorEnvelope),
        (status = 416, description = "Requested byte range not satisfiable")
    )
)]
pub async fn preview_media(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .media
        .preview_media(&profile, &bucket, &query.key, &headers)
        .await
}
