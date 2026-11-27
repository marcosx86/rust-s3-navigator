use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::AppState;
use crate::config::{
    AdhocTestProfileRequest, ChecksumMode, ConfigSource, CreateProfileRequest, ProfileListResponse,
    ProfileResponse, ProfileSource, ProfileTestResult, UpdateProfileRequest,
};
use crate::error::{AppError, ErrorBody, ErrorCode, ErrorEnvelope};
use crate::media::{
    ExifMetadata, FolderCoverItem, FolderCoverResponse, MediaMetadataResponse, ThumbSize,
    VideoMetadataSummary,
};
use crate::navigation::{
    BatchDeleteError, BreadcrumbItem, BucketEntry, BucketListResponse, CompletedPartInput,
    CopyObjectRequest, CreateFolderRequest, CreateFolderResponse, DeleteBatchRequest,
    DeleteBatchResponse, MediaFilter, MediaKind, MoveObjectRequest, MultipartCompleteRequest,
    MultipartCompleteResponse, MultipartInitiateRequest, MultipartInitiateResponse,
    MultipartPartResponse, NavItem, NavItemKind, ObjectListResponse, ObjectMetadataResponse,
    ObjectMutationResponse, ObjectTag, ObjectTagsPayload, PaginationMode, PicasaPagination,
    PresignMethod, PresignRequest, PresignResponse, SortField, SortOrder, UploadObjectResponse,
};
use crate::permissions::{
    AclGrantInfo, AclResponse, BucketPermissionReport, BucketPolicyResponse, CapabilityDecision,
    CapabilityKey, CapabilitySource, CapabilityStatus, PermissionProbeRequest,
    PermissionSummaryBadge, PublicAccessBlockInfo, ServicePermissionReport,
};
use crate::streaming::{
    AudioStreamInfo, BrowserNativeSupport, ChapterInfo, ContainerInfo, CreateHlsSessionRequest,
    HlsAudioTrackSummary, HlsQuality, HlsSessionMode, HlsSessionResponse, HlsSessionStatus,
    HlsVideoRenditionSummary, PlaybackMode, PlaybackRecommendation, SubtitleSource,
    SubtitleTrackInfo, VideoStreamInfo, VideoTracksReport,
};
use crate::telemetry::{HealthResponse, ReadyResponse, SystemCapabilitiesResponse};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "rust-s3-navigator API",
        version = "0.1.0",
        description = "S3-compatible object storage navigator, permission engine, and media explorer API."
    ),
    tags(
        (name = "system", description = "Health, readiness, and runtime capabilities"),
        (name = "profiles", description = "S3 connection profiles and atomic config.toml persistence"),
        (name = "permissions", description = "Multi-layer S3 permission evaluation, policy, and ACL inspection"),
        (name = "navigation", description = "Bucket/prefix navigation, Google Picasa pagination, and permission-gated object operations"),
        (name = "media", description = "Media gallery thumbnails, EXIF inspection, storyboards, and folder covers"),
        (name = "video", description = "Direct HTTP Range video streaming, ffprobe tracks, WebVTT subtitles, and CMAF HLS remuxing")
    ),
    components(schemas(
        ErrorCode,
        ErrorBody,
        ErrorEnvelope,
        HealthResponse,
        ReadyResponse,
        SystemCapabilitiesResponse,
        ConfigSource,
        ProfileSource,
        ChecksumMode,
        ProfileResponse,
        ProfileListResponse,
        CreateProfileRequest,
        UpdateProfileRequest,
        AdhocTestProfileRequest,
        ProfileTestResult,
        CapabilityStatus,
        CapabilitySource,
        PermissionSummaryBadge,
        CapabilityKey,
        CapabilityDecision,
        ServicePermissionReport,
        BucketPermissionReport,
        PermissionProbeRequest,
        PublicAccessBlockInfo,
        BucketPolicyResponse,
        AclGrantInfo,
        AclResponse,
        BucketEntry,
        BucketListResponse,
        NavItemKind,
        MediaKind,
        MediaFilter,
        SortField,
        SortOrder,
        PaginationMode,
        BreadcrumbItem,
        NavItem,
        PicasaPagination,
        ObjectListResponse,
        CreateFolderRequest,
        CreateFolderResponse,
        ObjectMetadataResponse,
        UploadObjectResponse,
        MultipartInitiateRequest,
        MultipartInitiateResponse,
        MultipartPartResponse,
        CompletedPartInput,
        MultipartCompleteRequest,
        MultipartCompleteResponse,
        CopyObjectRequest,
        MoveObjectRequest,
        ObjectMutationResponse,
        DeleteBatchRequest,
        BatchDeleteError,
        DeleteBatchResponse,
        ObjectTag,
        ObjectTagsPayload,
        PresignMethod,
        PresignRequest,
        PresignResponse,
        ThumbSize,
        ExifMetadata,
        VideoMetadataSummary,
        MediaMetadataResponse,
        FolderCoverItem,
        FolderCoverResponse,
        BrowserNativeSupport,
        PlaybackMode,
        SubtitleSource,
        ContainerInfo,
        VideoStreamInfo,
        AudioStreamInfo,
        SubtitleTrackInfo,
        ChapterInfo,
        PlaybackRecommendation,
        VideoTracksReport,
        HlsSessionMode,
        HlsQuality,
        CreateHlsSessionRequest,
        HlsAudioTrackSummary,
        HlsVideoRenditionSummary,
        HlsSessionStatus,
        HlsSessionResponse
    ))
)]
pub struct ApiDoc;

#[utoipa::path(
    get,
    path = "/api/v1/profiles",
    tag = "profiles",
    responses(
        (status = 200, description = "Configured S3 profiles (secrets redacted)", body = ProfileListResponse)
    )
)]
pub async fn list_profiles(State(state): State<AppState>) -> Json<ProfileListResponse> {
    Json(state.config.list_profiles().await)
}

#[utoipa::path(
    post,
    path = "/api/v1/profiles",
    tag = "profiles",
    request_body = CreateProfileRequest,
    responses(
        (status = 201, description = "Profile created and persisted", body = ProfileResponse),
        (status = 409, description = "Profile ID conflict", body = ErrorEnvelope),
        (status = 422, description = "Validation or SSRF error", body = ErrorEnvelope)
    )
)]
pub async fn create_profile(
    State(state): State<AppState>,
    Json(req): Json<CreateProfileRequest>,
) -> Result<(StatusCode, Json<ProfileResponse>), AppError> {
    let created = state.config.create_profile(req).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}",
    tag = "profiles",
    params(
        ("profile_id" = String, Path, description = "Profile identifier")
    ),
    responses(
        (status = 200, description = "Profile details (secrets redacted)", body = ProfileResponse),
        (status = 404, description = "Profile not found", body = ErrorEnvelope)
    )
)]
pub async fn get_profile(
    State(state): State<AppState>,
    Path(profile_id): Path<String>,
) -> Result<Json<ProfileResponse>, AppError> {
    Ok(Json(state.config.get_profile_response(&profile_id).await?))
}

#[utoipa::path(
    put,
    path = "/api/v1/profiles/{profile_id}",
    tag = "profiles",
    params(
        ("profile_id" = String, Path, description = "Profile identifier")
    ),
    request_body = UpdateProfileRequest,
    responses(
        (status = 200, description = "Profile updated", body = ProfileResponse),
        (status = 404, description = "Profile not found", body = ErrorEnvelope),
        (status = 422, description = "Validation error", body = ErrorEnvelope)
    )
)]
pub async fn update_profile(
    State(state): State<AppState>,
    Path(profile_id): Path<String>,
    Json(req): Json<UpdateProfileRequest>,
) -> Result<Json<ProfileResponse>, AppError> {
    Ok(Json(state.config.update_profile(&profile_id, req).await?))
}

#[utoipa::path(
    delete,
    path = "/api/v1/profiles/{profile_id}",
    tag = "profiles",
    params(
        ("profile_id" = String, Path, description = "Profile identifier")
    ),
    responses(
        (status = 204, description = "Profile deleted"),
        (status = 404, description = "Profile not found", body = ErrorEnvelope),
        (status = 422, description = "Runtime-only profile cannot be deleted", body = ErrorEnvelope)
    )
)]
pub async fn delete_profile(
    State(state): State<AppState>,
    Path(profile_id): Path<String>,
) -> Result<StatusCode, AppError> {
    state.config.delete_profile(&profile_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/default",
    tag = "profiles",
    params(
        ("profile_id" = String, Path, description = "Profile identifier")
    ),
    responses(
        (status = 200, description = "Default profile updated", body = ProfileResponse),
        (status = 404, description = "Profile not found", body = ErrorEnvelope)
    )
)]
pub async fn set_default_profile(
    State(state): State<AppState>,
    Path(profile_id): Path<String>,
) -> Result<Json<ProfileResponse>, AppError> {
    Ok(Json(state.config.set_default_profile(&profile_id).await?))
}

#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/test",
    tag = "profiles",
    params(
        ("profile_id" = String, Path, description = "Profile identifier")
    ),
    responses(
        (status = 200, description = "Connectivity test diagnostics", body = ProfileTestResult),
        (status = 404, description = "Profile not found", body = ErrorEnvelope)
    )
)]
pub async fn test_profile(
    State(state): State<AppState>,
    Path(profile_id): Path<String>,
) -> Result<Json<ProfileTestResult>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(state.s3.test_connection(&profile).await))
}

#[utoipa::path(
    post,
    path = "/api/v1/profiles/test-adhoc",
    tag = "profiles",
    request_body = AdhocTestProfileRequest,
    responses(
        (status = 200, description = "Ad-hoc connectivity test diagnostics", body = ProfileTestResult),
        (status = 422, description = "Validation or SSRF error", body = ErrorEnvelope)
    )
)]
pub async fn test_adhoc_profile(
    State(state): State<AppState>,
    Json(req): Json<AdhocTestProfileRequest>,
) -> Result<Json<ProfileTestResult>, AppError> {
    let profile = state.config.resolve_adhoc_profile(req).await?;
    Ok(Json(state.s3.test_connection(&profile).await))
}

/// Registers all typed API routes onto an [`OpenApiRouter`] bound to `AppState`.
pub fn openapi_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(crate::telemetry::healthz))
        .routes(routes!(crate::telemetry::readyz))
        .routes(routes!(crate::telemetry::system_capabilities))
        .routes(routes!(list_profiles, create_profile))
        .routes(routes!(get_profile, update_profile, delete_profile))
        .routes(routes!(set_default_profile))
        .routes(routes!(test_profile))
        .routes(routes!(test_adhoc_profile))
        .routes(routes!(crate::permissions::routes::get_service_permissions))
        .routes(routes!(crate::permissions::routes::get_bucket_permissions))
        .routes(routes!(
            crate::permissions::routes::probe_bucket_permissions
        ))
        .routes(routes!(crate::permissions::routes::get_bucket_policy))
        .routes(routes!(
            crate::permissions::routes::get_bucket_or_object_acl
        ))
        .routes(routes!(crate::navigation::routes::list_buckets))
        .routes(routes!(crate::navigation::routes::list_objects))
        .routes(routes!(crate::navigation::routes::create_folder))
        .routes(routes!(crate::navigation::routes::get_object_metadata))
        .routes(routes!(crate::navigation::routes::download_object))
        .routes(routes!(
            crate::navigation::routes::upload_object,
            crate::navigation::routes::delete_object
        ))
        .routes(routes!(crate::navigation::routes::initiate_multipart))
        .routes(routes!(crate::navigation::routes::upload_multipart_part))
        .routes(routes!(crate::navigation::routes::complete_multipart))
        .routes(routes!(crate::navigation::routes::abort_multipart))
        .routes(routes!(crate::navigation::routes::copy_object))
        .routes(routes!(crate::navigation::routes::move_object))
        .routes(routes!(crate::navigation::routes::delete_batch))
        .routes(routes!(
            crate::navigation::routes::get_object_tags,
            crate::navigation::routes::put_object_tags
        ))
        .routes(routes!(crate::navigation::routes::presign_object))
        .routes(routes!(crate::media::routes::get_media_thumbnail))
        .routes(routes!(crate::media::routes::get_media_metadata))
        .routes(routes!(crate::media::routes::get_folder_cover))
        .routes(routes!(crate::media::routes::get_storyboard_vtt))
        .routes(routes!(crate::media::routes::get_storyboard_jpg))
        .routes(routes!(crate::media::routes::preview_media))
        .routes(routes!(
            crate::streaming::routes::stream_video,
            crate::streaming::routes::head_video
        ))
        .routes(routes!(crate::streaming::routes::get_video_tracks))
        .routes(routes!(crate::streaming::routes::get_video_subtitle))
        .routes(routes!(crate::streaming::routes::create_hls_session))
        .routes(routes!(crate::streaming::routes::get_hls_master_playlist))
        .routes(routes!(crate::streaming::routes::get_hls_rendition_file))
        .routes(routes!(crate::streaming::routes::delete_hls_session))
}

/// Generates the formatted OpenAPI 3.1 JSON string without booting the server.
pub fn export_openapi_json() -> Result<String, AppError> {
    let (_, api) = openapi_router().split_for_parts();
    serde_json::to_string_pretty(&api)
        .map_err(|err| AppError::internal(format!("Failed to serialize OpenAPI JSON: {err}")))
}
