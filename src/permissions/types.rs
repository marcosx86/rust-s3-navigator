use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::config::StoredProfile;
use crate::error::AppError;

/// Effective authorization outcome for a capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStatus {
    Allowed,
    Denied,
    Unknown,
    Unsupported,
}

/// Origin that produced a [`CapabilityDecision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    Policy,
    Acl,
    Probe,
    WriteProbe,
    Derived,
    ObservedError,
    DefaultAnonymous,
}

/// Summary badge classification for a bucket/prefix capability matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionSummaryBadge {
    ReadWrite,
    ReadOnly,
    WriteOnly,
    ListOnly,
    Restricted,
}

/// Complete capability taxonomy tracked across service, bucket, and prefix/object scopes.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKey {
    // Service scope
    ListBuckets,
    CreateBucket,
    // Bucket scope
    HeadBucket,
    ListObjects,
    GetBucketLocation,
    GetBucketVersioning,
    GetBucketPolicy,
    GetBucketAcl,
    GetBucketCors,
    ListMultipartUploads,
    // Prefix / Object scope
    ReadObject,
    ReadObjectTags,
    ReadObjectAcl,
    PresignGet,
    WriteObject,
    WriteObjectTags,
    DeleteObject,
    AbortMultipartUpload,
    // Derived prefix / object capabilities
    CopyObject,
    RenameOrMove,
    PresignPut,
}

impl CapabilityKey {
    pub const ALL: &'static [Self] = &[
        Self::ListBuckets,
        Self::CreateBucket,
        Self::HeadBucket,
        Self::ListObjects,
        Self::GetBucketLocation,
        Self::GetBucketVersioning,
        Self::GetBucketPolicy,
        Self::GetBucketAcl,
        Self::GetBucketCors,
        Self::ListMultipartUploads,
        Self::ReadObject,
        Self::ReadObjectTags,
        Self::ReadObjectAcl,
        Self::PresignGet,
        Self::WriteObject,
        Self::WriteObjectTags,
        Self::DeleteObject,
        Self::AbortMultipartUpload,
        Self::CopyObject,
        Self::RenameOrMove,
        Self::PresignPut,
    ];

    pub const BUCKET_AND_OBJECT: &'static [Self] = &[
        Self::HeadBucket,
        Self::ListObjects,
        Self::GetBucketLocation,
        Self::GetBucketVersioning,
        Self::GetBucketPolicy,
        Self::GetBucketAcl,
        Self::GetBucketCors,
        Self::ListMultipartUploads,
        Self::ReadObject,
        Self::ReadObjectTags,
        Self::ReadObjectAcl,
        Self::PresignGet,
        Self::WriteObject,
        Self::WriteObjectTags,
        Self::DeleteObject,
        Self::AbortMultipartUpload,
        Self::CopyObject,
        Self::RenameOrMove,
        Self::PresignPut,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ListBuckets => "list_buckets",
            Self::CreateBucket => "create_bucket",
            Self::HeadBucket => "head_bucket",
            Self::ListObjects => "list_objects",
            Self::GetBucketLocation => "get_bucket_location",
            Self::GetBucketVersioning => "get_bucket_versioning",
            Self::GetBucketPolicy => "get_bucket_policy",
            Self::GetBucketAcl => "get_bucket_acl",
            Self::GetBucketCors => "get_bucket_cors",
            Self::ListMultipartUploads => "list_multipart_uploads",
            Self::ReadObject => "read_object",
            Self::ReadObjectTags => "read_object_tags",
            Self::ReadObjectAcl => "read_object_acl",
            Self::PresignGet => "presign_get",
            Self::WriteObject => "write_object",
            Self::WriteObjectTags => "write_object_tags",
            Self::DeleteObject => "delete_object",
            Self::AbortMultipartUpload => "abort_multipart_upload",
            Self::CopyObject => "copy_object",
            Self::RenameOrMove => "rename_or_move",
            Self::PresignPut => "presign_put",
        }
    }

    pub fn s3_actions(&self) -> Vec<String> {
        let actions: &[&str] = match self {
            Self::ListBuckets => &["s3:ListAllMyBuckets"],
            Self::CreateBucket => &["s3:CreateBucket"],
            Self::HeadBucket | Self::ListObjects => &["s3:ListBucket"],
            Self::GetBucketLocation => &["s3:GetBucketLocation"],
            Self::GetBucketVersioning => &["s3:GetBucketVersioning"],
            Self::GetBucketPolicy => &["s3:GetBucketPolicy"],
            Self::GetBucketAcl => &["s3:GetBucketAcl"],
            Self::GetBucketCors => &["s3:GetBucketCors"],
            Self::ListMultipartUploads => &["s3:ListBucketMultipartUploads"],
            Self::ReadObject | Self::PresignGet => &["s3:GetObject"],
            Self::ReadObjectTags => &["s3:GetObjectTagging"],
            Self::ReadObjectAcl => &["s3:GetObjectAcl"],
            Self::WriteObject | Self::PresignPut => &["s3:PutObject"],
            Self::WriteObjectTags => &["s3:PutObjectTagging"],
            Self::DeleteObject => &["s3:DeleteObject"],
            Self::AbortMultipartUpload => &["s3:AbortMultipartUpload"],
            Self::CopyObject => &["s3:GetObject", "s3:PutObject"],
            Self::RenameOrMove => &["s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
        };
        actions.iter().map(|s| (*s).to_string()).collect()
    }
}

/// Decision entry returned for each capability in permission reports.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CapabilityDecision {
    pub status: CapabilityStatus,
    pub source: CapabilitySource,
    pub reason: String,
    pub s3_actions: Vec<String>,
    pub checked_at: DateTime<Utc>,
}

impl CapabilityDecision {
    pub fn new(
        cap: CapabilityKey,
        status: CapabilityStatus,
        source: CapabilitySource,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            status,
            source,
            reason: reason.into(),
            s3_actions: cap.s3_actions(),
            checked_at: Utc::now(),
        }
    }
}

/// Service-level permission evaluation report (`GET /api/v1/profiles/{profile_id}/permissions`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServicePermissionReport {
    pub profile_id: String,
    pub anonymous: bool,
    pub capabilities: BTreeMap<String, CapabilityDecision>,
    #[serde(default)]
    pub notes: Vec<String>,
    pub evaluated_at: DateTime<Utc>,
}

/// Full bucket + prefix/object effective capability report.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BucketPermissionReport {
    pub profile_id: String,
    pub bucket: String,
    pub prefix: String,
    pub effective_prefix: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub summary_badge: PermissionSummaryBadge,
    pub capabilities: BTreeMap<String, CapabilityDecision>,
    pub policy_evaluated: bool,
    pub acl_evaluated: bool,
    pub write_probe_executed: bool,
    pub evaluated_at: DateTime<Utc>,
}

/// Request payload for `POST .../permissions/probe`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct PermissionProbeRequest {
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub include_write_probe: bool,
    #[serde(default)]
    pub force_refresh: bool,
}

/// Public Access Block flags attached to a bucket, when supported and readable.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PublicAccessBlockInfo {
    pub block_public_acls: bool,
    pub ignore_public_acls: bool,
    pub block_public_policy: bool,
    pub restrict_public_buckets: bool,
}

/// Response for `GET .../buckets/{bucket}/policy`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BucketPolicyResponse {
    pub bucket: String,
    pub has_policy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_json: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_public: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_access_block: Option<PublicAccessBlockInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_if_denied: Option<String>,
}

/// Single parsed S3 ACL grant entry.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AclGrantInfo {
    pub grantee_type: String,
    pub grantee: String,
    pub permission: String,
}

/// Response for `GET .../buckets/{bucket}/acl`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AclResponse {
    pub bucket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_display_name: Option<String>,
    #[serde(default)]
    pub grants: Vec<AclGrantInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Normalizes a profile `root_prefix` (`""` / `"/"` -> `None`; `"media"` -> `Some("media/")`).
pub fn normalize_root_prefix(root: Option<&str>) -> Option<String> {
    let trimmed = root?.trim().trim_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("{trimmed}/"))
    }
}

/// Normalizes a prefix or key and enforces `profile.root_prefix` jail and traversal protections.
///
/// Returns `(effective_prefix, effective_key)`.
pub fn enforce_root_prefix_scope(
    profile: &StoredProfile,
    bucket: &str,
    requested_prefix: Option<&str>,
    requested_key: Option<&str>,
) -> Result<(String, Option<String>), AppError> {
    if bucket.trim().is_empty() || bucket.contains('/') || bucket.contains("..") {
        return Err(AppError::validation(format!(
            "Invalid bucket name '{bucket}'."
        )));
    }

    let root = normalize_root_prefix(profile.root_prefix.as_deref());

    let norm_prefix = match requested_prefix {
        Some(raw) => {
            if has_traversal(raw) {
                return Err(AppError::s3_access_denied(
                    "access_prefix",
                    format!("s3://{bucket}/{raw}"),
                    "Requested prefix contains '..' traversal outside root_prefix.",
                ));
            }
            let trimmed = raw.trim().trim_start_matches('/');
            if trimmed.is_empty() {
                String::new()
            } else if trimmed.ends_with('/') {
                trimmed.to_string()
            } else {
                format!("{trimmed}/")
            }
        }
        None => String::new(),
    };

    let norm_key = match requested_key {
        Some(raw) => {
            if has_traversal(raw) {
                return Err(AppError::s3_access_denied(
                    "access_key",
                    format!("s3://{bucket}/{raw}"),
                    "Requested key contains '..' traversal outside root_prefix.",
                ));
            }
            let trimmed = raw.trim_start_matches('/');
            if trimmed.is_empty() {
                return Err(AppError::validation("Object key cannot be empty."));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    if let Some(ref root_prefix) = root {
        let effective_prefix = if norm_prefix.is_empty() {
            root_prefix.clone()
        } else if norm_prefix.starts_with(root_prefix.as_str()) {
            norm_prefix
        } else {
            return Err(AppError::s3_access_denied(
                "access_prefix",
                format!("s3://{bucket}/{norm_prefix}"),
                format!("Requested prefix '{norm_prefix}' is outside root_prefix '{root_prefix}'."),
            ));
        };

        if let Some(ref key) = norm_key
            && !key.starts_with(root_prefix.as_str())
        {
            return Err(AppError::s3_access_denied(
                "access_key",
                format!("s3://{bucket}/{key}"),
                format!("Requested key '{key}' is outside root_prefix '{root_prefix}'."),
            ));
        }

        return Ok((effective_prefix, norm_key));
    }

    Ok((norm_prefix, norm_key))
}

fn has_traversal(path: &str) -> bool {
    path.split(['/', '\\']).any(|seg| seg == "..")
}

/// Computes derived capabilities (`presign_get`, `presign_put`, `copy_object`, `rename_or_move`).
pub fn recompute_derived_capabilities(
    caps: &mut BTreeMap<String, CapabilityDecision>,
    anonymous: bool,
) {
    let get_status = |k: CapabilityKey| -> CapabilityStatus {
        caps.get(k.as_str())
            .map(|d| d.status)
            .unwrap_or(CapabilityStatus::Unknown)
    };

    let read_status = get_status(CapabilityKey::ReadObject);
    let write_status = get_status(CapabilityKey::WriteObject);
    let delete_status = get_status(CapabilityKey::DeleteObject);

    let presign_get = if anonymous {
        CapabilityDecision::new(
            CapabilityKey::PresignGet,
            CapabilityStatus::Denied,
            CapabilitySource::DefaultAnonymous,
            "Presigned GET URLs require credentials (profile is anonymous).",
        )
    } else if read_status == CapabilityStatus::Denied {
        CapabilityDecision::new(
            CapabilityKey::PresignGet,
            CapabilityStatus::Denied,
            CapabilitySource::Derived,
            "Presign GET disabled because read_object is denied.",
        )
    } else {
        CapabilityDecision::new(
            CapabilityKey::PresignGet,
            CapabilityStatus::Allowed,
            CapabilitySource::Derived,
            "Credentials are present and read_object is not denied.",
        )
    };
    caps.insert(CapabilityKey::PresignGet.as_str().to_string(), presign_get);

    let presign_put = if anonymous {
        CapabilityDecision::new(
            CapabilityKey::PresignPut,
            CapabilityStatus::Denied,
            CapabilitySource::DefaultAnonymous,
            "Presigned PUT URLs require credentials (profile is anonymous).",
        )
    } else if write_status == CapabilityStatus::Denied {
        CapabilityDecision::new(
            CapabilityKey::PresignPut,
            CapabilityStatus::Denied,
            CapabilitySource::Derived,
            "Presign PUT disabled because write_object is denied.",
        )
    } else {
        CapabilityDecision::new(
            CapabilityKey::PresignPut,
            CapabilityStatus::Allowed,
            CapabilitySource::Derived,
            "Credentials are present and write_object is not denied.",
        )
    };
    caps.insert(CapabilityKey::PresignPut.as_str().to_string(), presign_put);

    let (copy_status, copy_reason) = if read_status == CapabilityStatus::Denied
        || write_status == CapabilityStatus::Denied
    {
        (
            CapabilityStatus::Denied,
            "Copy requires both read_object and write_object permissions.",
        )
    } else if read_status == CapabilityStatus::Allowed && write_status == CapabilityStatus::Allowed
    {
        (
            CapabilityStatus::Allowed,
            "Both read_object and write_object are allowed.",
        )
    } else {
        (
            CapabilityStatus::Unknown,
            "Write permission has not been verified yet.",
        )
    };
    caps.insert(
        CapabilityKey::CopyObject.as_str().to_string(),
        CapabilityDecision::new(
            CapabilityKey::CopyObject,
            copy_status,
            CapabilitySource::Derived,
            copy_reason,
        ),
    );

    let (move_status, move_reason) = if read_status == CapabilityStatus::Denied
        || write_status == CapabilityStatus::Denied
        || delete_status == CapabilityStatus::Denied
    {
        (
            CapabilityStatus::Denied,
            "Move/rename requires read_object, write_object, and delete_object permissions.",
        )
    } else if read_status == CapabilityStatus::Allowed
        && write_status == CapabilityStatus::Allowed
        && delete_status == CapabilityStatus::Allowed
    {
        (
            CapabilityStatus::Allowed,
            "read_object, write_object, and delete_object are all allowed.",
        )
    } else {
        (
            CapabilityStatus::Unknown,
            "Write/delete permissions have not been verified yet.",
        )
    };
    caps.insert(
        CapabilityKey::RenameOrMove.as_str().to_string(),
        CapabilityDecision::new(
            CapabilityKey::RenameOrMove,
            move_status,
            CapabilitySource::Derived,
            move_reason,
        ),
    );
}

/// Summarizes the capability map into a UI-friendly permission badge.
pub fn compute_summary_badge(
    caps: &BTreeMap<String, CapabilityDecision>,
) -> PermissionSummaryBadge {
    let status = |k: CapabilityKey| -> CapabilityStatus {
        caps.get(k.as_str())
            .map(|d| d.status)
            .unwrap_or(CapabilityStatus::Unknown)
    };

    let list = status(CapabilityKey::ListObjects);
    let read = status(CapabilityKey::ReadObject);
    let write = status(CapabilityKey::WriteObject);

    if read == CapabilityStatus::Allowed && write == CapabilityStatus::Allowed {
        PermissionSummaryBadge::ReadWrite
    } else if write == CapabilityStatus::Allowed && read != CapabilityStatus::Allowed {
        PermissionSummaryBadge::WriteOnly
    } else if read == CapabilityStatus::Allowed {
        PermissionSummaryBadge::ReadOnly
    } else if list == CapabilityStatus::Allowed {
        PermissionSummaryBadge::ListOnly
    } else {
        PermissionSummaryBadge::Restricted
    }
}
