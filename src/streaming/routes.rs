use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};

use crate::AppState;
use crate::error::{AppError, ErrorEnvelope};
use crate::navigation::KeyQuery;
use crate::streaming::hls::{CreateHlsSessionRequest, HlsSessionResponse};
use crate::streaming::tracks::VideoTracksReport;

/// Progressive HTTP Range video stream backed by an aligned S3 read-ahead ring buffer (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/stream",
    tag = "video",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "Full progressive video stream"),
        (status = 206, description = "Ranged video slice"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Video object not found", body = ErrorEnvelope),
        (status = 416, description = "Requested byte range not satisfiable", body = ErrorEnvelope)
    )
)]
pub async fn stream_video(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .streaming
        .stream_video(&profile, &bucket, &query.key, &headers, false)
        .await
}

/// `HEAD` metadata probe for progressive video streaming (`Accept-Ranges`, `Content-Length`, `ETag`, `Last-Modified`).
#[utoipa::path(
    head,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/stream",
    tag = "video",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "Stream headers"),
        (status = 206, description = "Ranged stream headers"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Video object not found", body = ErrorEnvelope),
        (status = 416, description = "Requested byte range not satisfiable", body = ErrorEnvelope)
    )
)]
pub async fn head_video(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .streaming
        .stream_video(&profile, &bucket, &query.key, &headers, true)
        .await
}

/// Inspect video/audio/subtitle streams, chapters, sidecar `.vtt`/`.srt` files, and recommended playback transport (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/tracks",
    tag = "video",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "Detected container streams, chapters, and sidecars", body = VideoTracksReport),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Video object not found", body = ErrorEnvelope),
        (status = 415, description = "Video container unreadable or unsupported", body = ErrorEnvelope)
    )
)]
pub async fn get_video_tracks(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
) -> Result<Json<VideoTracksReport>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .streaming
            .get_video_tracks(&profile, &bucket, &query.key)
            .await?,
    ))
}

/// Serve normalized WebVTT subtitle track (`{track_id}.vtt`, e.g., `embedded-3.vtt` or `sidecar-srt-0.vtt`) (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/subtitles/{track_file}",
    tag = "video",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        ("track_file" = String, Path, description = "Subtitle filename ending with .vtt (e.g. embedded-3.vtt)"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "WebVTT subtitle track (text/vtt)"),
        (status = 304, description = "Subtitle unchanged"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Subtitle track or video not found", body = ErrorEnvelope),
        (status = 415, description = "Bitmap or unsupported subtitle codec", body = ErrorEnvelope)
    )
)]
pub async fn get_video_subtitle(
    State(state): State<AppState>,
    Path((profile_id, bucket, track_file)): Path<(String, String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .streaming
        .get_subtitle_vtt(&profile, &bucket, &query.key, &track_file, &headers)
        .await
}

/// Create or reuse an on-the-fly HLS v7 (`fMP4`/CMAF) multi-audio packaging session.
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/hls/sessions",
    tag = "video",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name")
    ),
    request_body = CreateHlsSessionRequest,
    responses(
        (status = 201, description = "New HLS session ready for playback", body = HlsSessionResponse),
        (status = 200, description = "Reused existing deduplicated HLS session", body = HlsSessionResponse),
        (status = 403, description = "Access denied or transcoding disabled", body = ErrorEnvelope),
        (status = 404, description = "Video object not found", body = ErrorEnvelope),
        (status = 415, description = "Unsupported container or codec", body = ErrorEnvelope)
    )
)]
pub async fn create_hls_session(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Json(req): Json<CreateHlsSessionRequest>,
) -> Result<(StatusCode, Json<HlsSessionResponse>), AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    let (status, resp) = state
        .streaming
        .create_hls_session(&profile, &bucket, &req)
        .await?;
    Ok((status, Json(resp)))
}

/// Fetch rewritten HLS v7 `master.m3u8` containing `#EXT-X-MEDIA:TYPE=AUDIO` renditions.
#[utoipa::path(
    get,
    path = "/api/v1/video/hls/{session_id}/master.m3u8",
    tag = "video",
    params(
        ("session_id" = String, Path, description = "HLS session identifier")
    ),
    responses(
        (status = 200, description = "HLS master playlist"),
        (status = 404, description = "HLS session not found", body = ErrorEnvelope)
    )
)]
pub async fn get_hls_master_playlist(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Response, AppError> {
    state
        .streaming
        .hls_manager()
        .get_master_playlist(&session_id)
        .await
}

/// Fetch HLS rendition media playlist (`playlist.m3u8`), CMAF init MP4 (`init*.mp4`), or `.m4s` segment.
#[utoipa::path(
    get,
    path = "/api/v1/video/hls/{session_id}/{rendition}/{file}",
    tag = "video",
    params(
        ("session_id" = String, Path, description = "HLS session identifier"),
        ("rendition" = String, Path, description = "Rendition directory (e.g. v0, a0)"),
        ("file" = String, Path, description = "Playlist or media segment filename")
    ),
    responses(
        (status = 200, description = "HLS playlist, init MP4, or CMAF media segment"),
        (status = 404, description = "HLS session or asset not found", body = ErrorEnvelope)
    )
)]
pub async fn get_hls_rendition_file(
    State(state): State<AppState>,
    Path((session_id, rendition, file)): Path<(String, String, String)>,
) -> Result<Response, AppError> {
    state
        .streaming
        .hls_manager()
        .get_rendition_file(&session_id, &rendition, &file)
        .await
}

/// Terminate any active FFmpeg process and delete temporary HLS segments for a session.
#[utoipa::path(
    delete,
    path = "/api/v1/video/hls/{session_id}",
    tag = "video",
    params(
        ("session_id" = String, Path, description = "HLS session identifier")
    ),
    responses(
        (status = 204, description = "HLS session terminated and cleaned up"),
        (status = 404, description = "HLS session not found", body = ErrorEnvelope)
    )
)]
pub async fn delete_hls_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<StatusCode, AppError> {
    state
        .streaming
        .hls_manager()
        .delete_session(&session_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
