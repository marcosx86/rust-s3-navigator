use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::permissions::BucketPermissionReport;

/// Bucket entry returned by `GET /api/v1/profiles/{profile_id}/buckets`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BucketEntry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creation_date: Option<DateTime<Utc>>,
    /// `"listed"` when returned from `ListBuckets`, `"direct_configured"` on `default_bucket` fallback.
    pub access: String,
}

/// Bucket list payload with graceful single-bucket fallback status.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BucketListResponse {
    pub profile_id: String,
    pub source: String,
    pub list_buckets_denied: bool,
    pub buckets: Vec<BucketEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Kind of entry in a prefix listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NavItemKind {
    Folder,
    Object,
}

/// High-level media classification used by gallery views and filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Folder,
    Image,
    Video,
    Audio,
    Other,
}

/// Filter value accepted by `media_type` on object listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaFilter {
    #[default]
    All,
    Image,
    Video,
    Audio,
    Other,
}

/// Sort field for object/folder listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortField {
    #[default]
    Name,
    Size,
    LastModified,
    Type,
}

/// Sort direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    Asc,
    Desc,
}

/// Execution mode of the hybrid Picasa paginator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaginationMode {
    Indexed,
    Bookmarked,
}

/// Breadcrumb trail segment inside a bucket.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BreadcrumbItem {
    pub label: String,
    pub prefix: String,
}

/// Folder or object entry in a Picasa paginated listing.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NavItem {
    pub kind: NavItemKind,
    pub key: String,
    pub name: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub media_kind: MediaKind,
}

/// Picasa-style numbered pagination metadata (`None` entries represent ellipsis).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PicasaPagination {
    pub page: u32,
    pub per_page: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_folders: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_objects: Option<usize>,
    pub total_pages: u32,
    pub has_prev: bool,
    pub has_next: bool,
    pub mode: PaginationMode,
    pub truncated: bool,
    pub pages: Vec<Option<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Paginated folder + object response paired with single-trip effective permissions.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ObjectListResponse {
    pub bucket: String,
    pub prefix: String,
    pub effective_prefix: String,
    pub breadcrumbs: Vec<BreadcrumbItem>,
    pub items: Vec<NavItem>,
    pub pagination: PicasaPagination,
    pub effective_permissions: BucketPermissionReport,
}

const fn default_page() -> u32 {
    1
}

const fn default_per_page() -> u32 {
    48
}

const fn default_true() -> bool {
    true
}

/// Query parameters for `GET /api/v1/profiles/{profile_id}/buckets/{bucket}/objects`.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct ListObjectsQuery {
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_per_page")]
    pub per_page: u32,
    #[serde(default)]
    pub sort: SortField,
    #[serde(default)]
    pub order: SortOrder,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub media_type: MediaFilter,
    #[serde(default = "default_true")]
    pub include_folders: bool,
    #[serde(default)]
    pub refresh: bool,
}

/// Query parameter passing an exact S3 object key (`?key=...`).
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct KeyQuery {
    pub key: String,
}

/// Request body for `POST .../folders`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateFolderRequest {
    #[serde(default)]
    pub prefix: Option<String>,
    pub name: String,
}

/// Response for `POST .../folders`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateFolderResponse {
    pub key: String,
    pub effective_prefix: String,
}

/// Detailed `HeadObject` metadata payload.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ObjectMetadataResponse {
    pub bucket: String,
    pub key: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<String>,
    #[serde(default)]
    pub user_metadata: BTreeMap<String, String>,
    pub media_kind: MediaKind,
}

/// Response for single-part `PUT .../object`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UploadObjectResponse {
    pub bucket: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Request body for `POST .../multipart/initiate`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct MultipartInitiateRequest {
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub user_metadata: Option<BTreeMap<String, String>>,
}

/// Response for `POST .../multipart/initiate`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MultipartInitiateResponse {
    pub upload_id: String,
    pub key: String,
    pub min_part_size_bytes: u64,
}

/// Response for `PUT .../multipart/{upload_id}/parts/{part_number}`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MultipartPartResponse {
    pub part_number: i32,
    pub etag: String,
}

/// Completed part descriptor supplied to `POST .../multipart/{upload_id}/complete`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CompletedPartInput {
    pub part_number: i32,
    pub etag: String,
}

/// Request body for `POST .../multipart/{upload_id}/complete`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MultipartCompleteRequest {
    pub parts: Vec<CompletedPartInput>,
}

/// Response for `POST .../multipart/{upload_id}/complete`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MultipartCompleteResponse {
    pub bucket: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
}

/// Request body for `POST .../objects/copy`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CopyObjectRequest {
    #[serde(default)]
    pub source_bucket: Option<String>,
    pub source_key: String,
    pub destination_key: String,
    #[serde(default)]
    pub overwrite: bool,
}

/// Request body for `POST .../objects/move`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MoveObjectRequest {
    pub source_key: String,
    pub destination_key: String,
    #[serde(default)]
    pub overwrite: bool,
}

/// Response for copy/move operations.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ObjectMutationResponse {
    pub bucket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    pub destination_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

/// Request body for `POST .../objects/delete-batch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct DeleteBatchRequest {
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub recursive_prefix: Option<String>,
    #[serde(default)]
    pub confirm_prefix: Option<String>,
}

/// Per-key failure returned by S3 `DeleteObjects`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BatchDeleteError {
    pub key: String,
    pub code: String,
    pub message: String,
}

/// Result of `POST .../objects/delete-batch`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeleteBatchResponse {
    pub deleted: Vec<String>,
    #[serde(default)]
    pub errors: Vec<BatchDeleteError>,
}

/// Single S3 object tag key/value pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ObjectTag {
    pub key: String,
    pub value: String,
}

/// Payload for `GET/PUT .../object/tags`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ObjectTagsPayload {
    #[serde(default)]
    pub tags: Vec<ObjectTag>,
}

/// Allowed HTTP methods for presigned URL generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum PresignMethod {
    #[serde(alias = "get")]
    Get,
    #[serde(alias = "put")]
    Put,
}

/// Request body for `POST .../object/presign`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PresignRequest {
    pub key: String,
    pub method: PresignMethod,
    #[serde(default)]
    pub expires_in_secs: Option<u64>,
}

/// Response for `POST .../object/presign`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PresignResponse {
    pub url: String,
    pub method: PresignMethod,
    pub expires_in_secs: u64,
    pub expires_at: DateTime<Utc>,
}

/// Classifies an S3 object into a [`MediaKind`] by file extension with content-type fallback.
pub fn classify_media_kind(key: &str, content_type: Option<&str>) -> MediaKind {
    if key.ends_with('/') {
        return MediaKind::Folder;
    }

    let basename = key.rsplit('/').next().unwrap_or(key);
    if let Some((_, ext)) = basename.rsplit_once('.') {
        match ext.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "bmp" | "tif" | "tiff" | "svg" => {
                return MediaKind::Image;
            }
            "mp4" | "m4v" | "webm" | "mkv" | "mov" | "avi" | "ts" | "m2ts" | "ogv" => {
                return MediaKind::Video;
            }
            "mp3" | "flac" | "wav" | "aac" | "m4a" | "ogg" | "opus" => {
                return MediaKind::Audio;
            }
            _ => {}
        }
    }

    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.starts_with("image/") {
            return MediaKind::Image;
        }
        if lower.starts_with("video/") {
            return MediaKind::Video;
        }
        if lower.starts_with("audio/") {
            return MediaKind::Audio;
        }
    }

    MediaKind::Other
}

/// Builds classic Google Picasa numbered page buttons with `None` representing ellipsis gaps.
pub fn build_picasa_page_window(page: u32, total_pages: u32) -> Vec<Option<u32>> {
    if total_pages == 0 {
        return Vec::new();
    }
    let clamped = page.clamp(1, total_pages);
    let mut visible = Vec::new();
    visible.push(1);
    let start = clamped.saturating_sub(2).max(1);
    let end = (clamped + 2).min(total_pages);
    for p in start..=end {
        if !visible.contains(&p) {
            visible.push(p);
        }
    }
    if !visible.contains(&total_pages) {
        visible.push(total_pages);
    }
    visible.sort_unstable();

    let mut out = Vec::with_capacity(visible.len() + 2);
    let mut prev = 0u32;
    for p in visible {
        if prev > 0 && p > prev + 1 {
            if p == prev + 2 {
                out.push(Some(prev + 1));
            } else {
                out.push(None);
            }
        }
        out.push(Some(p));
        prev = p;
    }
    out
}
