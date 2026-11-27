use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::Deserialize;
use utoipa::IntoParams;

use crate::AppState;
use crate::error::AppError;
use crate::permissions::types::{
    AclResponse, BucketPermissionReport, BucketPolicyResponse, PermissionProbeRequest,
    ServicePermissionReport,
};

#[derive(Debug, Deserialize, IntoParams)]
pub struct RefreshQuery {
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct BucketPermissionQuery {
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct AclQuery {
    #[serde(default)]
    pub key: Option<String>,
}

/// Evaluate service-level capabilities (`list_buckets`, `create_bucket`) for a profile.
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/permissions",
    tag = "permissions",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        RefreshQuery
    ),
    responses(
        (status = 200, description = "Service-level permission report", body = ServicePermissionReport),
        (status = 404, description = "Profile not found", body = crate::error::ErrorEnvelope)
    )
)]
pub async fn get_service_permissions(
    State(state): State<AppState>,
    Path(profile_id): Path<String>,
    Query(query): Query<RefreshQuery>,
) -> Result<Json<ServicePermissionReport>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .permissions
            .evaluate_service_permissions(&profile, query.refresh)
            .await?,
    ))
}

/// Evaluate effective bucket, prefix, and object capabilities using Layers 1 & 2.
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/permissions",
    tag = "permissions",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Target bucket name"),
        BucketPermissionQuery
    ),
    responses(
        (status = 200, description = "Effective bucket/prefix capability matrix", body = BucketPermissionReport),
        (status = 403, description = "Access denied (e.g., outside root_prefix)", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Profile not found", body = crate::error::ErrorEnvelope)
    )
)]
pub async fn get_bucket_permissions(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<BucketPermissionQuery>,
) -> Result<Json<BucketPermissionReport>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .permissions
            .evaluate_bucket_permissions(
                &profile,
                &bucket,
                query.prefix.as_deref(),
                query.key.as_deref(),
                false,
                query.refresh,
            )
            .await?,
    ))
}

/// Explicitly re-evaluate permissions with optional safe multipart write probe (Layer 3).
#[utoipa::path(
    post,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/permissions/probe",
    tag = "permissions",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Target bucket name")
    ),
    request_body = PermissionProbeRequest,
    responses(
        (status = 200, description = "Refreshed bucket capability matrix", body = BucketPermissionReport),
        (status = 403, description = "Access denied (e.g., outside root_prefix)", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Profile not found", body = crate::error::ErrorEnvelope)
    )
)]
pub async fn probe_bucket_permissions(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Json(req): Json<PermissionProbeRequest>,
) -> Result<Json<BucketPermissionReport>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .permissions
            .evaluate_bucket_permissions(
                &profile,
                &bucket,
                req.prefix.as_deref(),
                req.key.as_deref(),
                req.include_write_probe,
                req.force_refresh || req.include_write_probe,
            )
            .await?,
    ))
}

/// Inspect raw IAM bucket policy and public-access status (read-only).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/policy",
    tag = "permissions",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Target bucket name")
    ),
    responses(
        (status = 200, description = "Bucket policy inspection", body = BucketPolicyResponse),
        (status = 404, description = "Profile not found", body = crate::error::ErrorEnvelope)
    )
)]
pub async fn get_bucket_policy(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
) -> Result<Json<BucketPolicyResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .permissions
            .inspect_bucket_policy(&profile, &bucket)
            .await?,
    ))
}

/// Inspect bucket or object ACL grants (when supported and permitted).
#[utoipa::path(
    get,
    path = "/api/v1/profiles/{profile_id}/buckets/{bucket}/acl",
    tag = "permissions",
    params(
        ("profile_id" = String, Path, description = "Profile identifier"),
        ("bucket" = String, Path, description = "Target bucket name"),
        AclQuery
    ),
    responses(
        (status = 200, description = "Parsed ACL grants or unsupported status", body = AclResponse),
        (status = 403, description = "Access denied", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Profile not found", body = crate::error::ErrorEnvelope)
    )
)]
pub async fn get_bucket_or_object_acl(
    State(state): State<AppState>,
    Path((profile_id, bucket)): Path<(String, String)>,
    Query(query): Query<AclQuery>,
) -> Result<Json<AclResponse>, AppError> {
    let profile = state.config.get_effective_profile(&profile_id).await?;
    Ok(Json(
        state
            .permissions
            .inspect_acl(&profile, &bucket, query.key.as_deref())
            .await?,
    ))
}
