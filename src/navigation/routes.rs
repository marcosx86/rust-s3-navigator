use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};

use crate::AppState;
use crate::error::{AppError, ErrorEnvelope};
use crate::navigation::objects::MultipartPartTarget;
use crate::navigation::types::{
    BucketListResponse, CopyObjectRequest, CreateFolderRequest, CreateFolderResponse,
    DeleteBatchRequest, DeleteBatchResponse, KeyQuery, ListObjectsQuery, MoveObjectRequest,
    MultipartCompleteRequest, MultipartCompleteResponse, MultipartInitiateRequest,
    MultipartInitiateResponse, MultipartPartResponse, ObjectListResponse, ObjectMetadataResponse,
    ObjectMutationResponse, ObjectTagsPayload, PresignRequest, PresignResponse,
    UploadObjectResponse,
};

/// List buckets visible to a profile, falling back to `default_bucket` when `ListBuckets` is denied.
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier")
    ),
    responses(
        (status = 200, description = "Accessible buckets or single-bucket fallback", body = BucketListResponse),
        (status = 404, description = "Profile not found", body = ErrorEnvelope)
    )
)]
pub async fn list_buckets(
    State(state): State<AppState>,
    Path(profile_id): Path<String>,
) -> Result<Json<BucketListResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(state.navigation.list_buckets(&profile).await?))
}

/// Paginated Google Picasa-style listing of folders and objects under a prefix.
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        ListObjectsQuery
    ),
    responses(
        (status = 200, description = "Paginated folder/object listing with effective permissions", body = ObjectListResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 422, description = "Invalid query parameter", body = ErrorEnvelope)
    )
)]
pub async fn list_objects(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<ListObjectsQuery>,
) -> Result<Json<ObjectListResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .list_objects(&profile, &bucket, &query)
            .await?,
    ))
}

/// Create a folder marker (`<effective_prefix><name>/`).
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/folders",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name")
    ),
    request_body = CreateFolderRequest,
    responses(
        (status = 201, description = "Folder marker created", body = CreateFolderResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 422, description = "Invalid folder name", body = ErrorEnvelope)
    )
)]
pub async fn create_folder(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Json(req): Json<CreateFolderRequest>,
) -> Result<(StatusCode, Json<CreateFolderResponse>), AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    let created = state
        .navigation
        .create_folder(&profile, &bucket, req)
        .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// Retrieve object `HeadObject` metadata (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/metadata",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "Object metadata", body = ObjectMetadataResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Object not found", body = ErrorEnvelope)
    )
)]
pub async fn get_object_metadata(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
) -> Result<Json<ObjectMetadataResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .get_object_metadata(&profile, &bucket, &query.key)
            .await?,
    ))
}

/// Download an object as an attachment with optional HTTP `Range` support (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/download",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "Full object download stream"),
        (status = 206, description = "Partial content stream"),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 404, description = "Object not found", body = ErrorEnvelope),
        (status = 416, description = "Range not satisfiable", body = ErrorEnvelope)
    )
)]
pub async fn download_object(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .navigation
        .download_object(&profile, &bucket, &query.key, &headers)
        .await
}

/// Upload an object (`PUT .../object?key=...`) streaming the body directly to S3.
#[utoipa::path(
    put,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/object",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 200, description = "Object uploaded", body = UploadObjectResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn upload_object(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<UploadObjectResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .upload_object(&profile, &bucket, &query.key, &headers, body)
            .await?,
    ))
}

/// Initiate a multipart upload (`?key=...`).
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/initiate",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    request_body = MultipartInitiateRequest,
    responses(
        (status = 200, description = "Multipart upload initiated", body = MultipartInitiateResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn initiate_multipart(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    req: Option<Json<MultipartInitiateRequest>>,
) -> Result<Json<MultipartInitiateResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    let payload = req.map(|Json(r)| r).unwrap_or_default();
    Ok(Json(
        state
            .navigation
            .initiate_multipart(&profile, &bucket, &query.key, payload)
            .await?,
    ))
}

/// Upload one multipart part (`?key=...`).
#[utoipa::path(
    put,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/{upload_id}/parts/{part_number}",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        ("upload_id" = String, Path, description = "Multipart upload ID"),
        ("part_number" = i32, Path, description = "1-based part number"),
        KeyQuery
    ),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 200, description = "Part uploaded", body = MultipartPartResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn upload_multipart_part(
    State(state): State<AppState>,
    Path((profile_id, bucket, upload_id, part_number)): Path<(String, String, String, i32)>,
    Query(query): Query<KeyQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<MultipartPartResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .upload_multipart_part(
                &profile,
                &bucket,
                MultipartPartTarget {
                    upload_id: &upload_id,
                    part_number,
                    key: &query.key,
                },
                &headers,
                body,
            )
            .await?,
    ))
}

/// Complete a multipart upload (`?key=...`).
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/{upload_id}/complete",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        ("upload_id" = String, Path, description = "Multipart upload ID"),
        KeyQuery
    ),
    request_body = MultipartCompleteRequest,
    responses(
        (status = 200, description = "Multipart upload completed", body = MultipartCompleteResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn complete_multipart(
    State(state): State<AppState>,
    Path((profile_id, bucket, upload_id)): Path<(String, String, String)>,
    Query(query): Query<KeyQuery>,
    Json(req): Json<MultipartCompleteRequest>,
) -> Result<Json<MultipartCompleteResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .complete_multipart(&profile, &bucket, &upload_id, &query.key, req)
            .await?,
    ))
}

/// Abort a multipart upload (`?key=...`).
#[utoipa::path(
    delete,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/{upload_id}",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        ("upload_id" = String, Path, description = "Multipart upload ID"),
        KeyQuery
    ),
    responses(
        (status = 204, description = "Multipart upload aborted"),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn abort_multipart(
    State(state): State<AppState>,
    Path((profile_id, bucket, upload_id)): Path<(String, String, String)>,
    Query(query): Query<KeyQuery>,
) -> Result<StatusCode, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .navigation
        .abort_multipart(&profile, &bucket, &upload_id, &query.key)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Copy an object cleanly within or across buckets.
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects/copy",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Destination bucket name")
    ),
    request_body = CopyObjectRequest,
    responses(
        (status = 200, description = "Object copied", body = ObjectMutationResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 409, description = "Destination already exists", body = ErrorEnvelope)
    )
)]
pub async fn copy_object(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Json(req): Json<CopyObjectRequest>,
) -> Result<Json<ObjectMutationResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state.navigation.copy_object(&profile, &bucket, req).await?,
    ))
}

/// Move or rename an object (copy -> verify destination -> delete source).
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects/move",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name")
    ),
    request_body = MoveObjectRequest,
    responses(
        (status = 200, description = "Object moved", body = ObjectMutationResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 409, description = "Destination already exists", body = ErrorEnvelope)
    )
)]
pub async fn move_object(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Json(req): Json<MoveObjectRequest>,
) -> Result<Json<ObjectMutationResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state.navigation.move_object(&profile, &bucket, req).await?,
    ))
}

/// Delete a single object (`?key=...`).
#[utoipa::path(
    delete,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/object",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 204, description = "Object deleted"),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn delete_object(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
) -> Result<StatusCode, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    state
        .navigation
        .delete_object(&profile, &bucket, &query.key)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Batch delete explicit keys or recursively delete a confirmed prefix.
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects/delete-batch",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name")
    ),
    request_body = DeleteBatchRequest,
    responses(
        (status = 200, description = "Batch delete result", body = DeleteBatchResponse),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 422, description = "Missing confirmation or invalid request", body = ErrorEnvelope)
    )
)]
pub async fn delete_batch(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Json(req): Json<DeleteBatchRequest>,
) -> Result<Json<DeleteBatchResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .delete_batch(&profile, &bucket, req)
            .await?,
    ))
}

/// Read object tags (`?key=...`).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/tags",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    responses(
        (status = 200, description = "Object tag set", body = ObjectTagsPayload),
        (status = 403, description = "Access denied", body = ErrorEnvelope)
    )
)]
pub async fn get_object_tags(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
) -> Result<Json<ObjectTagsPayload>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .get_object_tags(&profile, &bucket, &query.key)
            .await?,
    ))
}

/// Replace object tags (`?key=...`).
#[utoipa::path(
    put,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/tags",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name"),
        KeyQuery
    ),
    request_body = ObjectTagsPayload,
    responses(
        (status = 200, description = "Object tags updated", body = ObjectTagsPayload),
        (status = 403, description = "Access denied", body = ErrorEnvelope),
        (status = 422, description = "Invalid tag limits", body = ErrorEnvelope)
    )
)]
pub async fn put_object_tags(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<KeyQuery>,
    Json(payload): Json<ObjectTagsPayload>,
) -> Result<Json<ObjectTagsPayload>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .put_object_tags(&profile, &bucket, &query.key, payload)
            .await?,
    ))
}

/// Generate a time-limited presigned GET or PUT URL for an object.
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/presign",
    tag = "navigation",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Bucket name")
    ),
    request_body = PresignRequest,
    responses(
        (status = 200, description = "Presigned URL generated", body = PresignResponse),
        (status = 403, description = "Access denied or anonymous profile", body = ErrorEnvelope)
    )
)]
pub async fn presign_object(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Json(req): Json<PresignRequest>,
) -> Result<Json<PresignResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .navigation
            .presign_object(&profile, &bucket, req)
            .await?,
    ))
}
