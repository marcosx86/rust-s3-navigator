use aws_sdk_s3::Client;
use aws_sdk_s3::error::SdkError;
use aws_smithy_types::error::metadata::ProvideErrorMetadata;
use uuid::Uuid;

use crate::permissions::acl_eval::{parse_bucket_acl_output, parse_object_acl_output};
use crate::permissions::types::{
    AclResponse, BucketPolicyResponse, CapabilityDecision, CapabilityKey, CapabilitySource,
    CapabilityStatus, PublicAccessBlockInfo,
};

/// Classification of an S3 probe error without leaking sensitive internals.
#[derive(Debug, Clone)]
pub enum ProbeErrorKind {
    Denied(String),
    Unsupported(String),
    NotFound(String),
    Transient(String),
}

pub fn classify_probe_error<E>(err: &SdkError<E>) -> ProbeErrorKind
where
    E: ProvideErrorMetadata + std::fmt::Debug,
{
    match err {
        SdkError::ServiceError(svc) => {
            let status = svc.raw().status().as_u16();
            let code = svc.err().code().unwrap_or("UnknownS3Error").to_string();

            if status == 403
                || code.eq_ignore_ascii_case("AccessDenied")
                || code.eq_ignore_ascii_case("Forbidden")
            {
                return ProbeErrorKind::Denied(code);
            }
            if status == 405
                || status == 501
                || code.eq_ignore_ascii_case("NotImplemented")
                || code.eq_ignore_ascii_case("MethodNotAllowed")
                || code.eq_ignore_ascii_case("AccessControlListNotSupported")
            {
                return ProbeErrorKind::Unsupported(code);
            }
            if status == 404
                || code.eq_ignore_ascii_case("NoSuchBucketPolicy")
                || code.eq_ignore_ascii_case("NoSuchCORSConfiguration")
                || code.eq_ignore_ascii_case("NoSuchPublicAccessBlockConfiguration")
                || code.eq_ignore_ascii_case("NoSuchKey")
                || code.eq_ignore_ascii_case("NoSuchTagSet")
            {
                return ProbeErrorKind::NotFound(code);
            }
            ProbeErrorKind::Transient(format!("HTTP {status} ({code})"))
        }
        SdkError::TimeoutError(_) => ProbeErrorKind::Transient("Request timed out".to_string()),
        SdkError::DispatchFailure(df) => {
            ProbeErrorKind::Transient(format!("Connection failure: {df:?}"))
        }
        other => ProbeErrorKind::Transient(format!("SDK error: {other:?}")),
    }
}

pub enum PolicyFetchResult {
    Present(String),
    Absent,
    Denied(String),
    Unsupported(String),
    Error(String),
}

pub async fn fetch_bucket_policy(client: &Client, bucket: &str) -> PolicyFetchResult {
    match client.get_bucket_policy().bucket(bucket).send().await {
        Ok(out) => match out.policy() {
            Some(p) if !p.trim().is_empty() => PolicyFetchResult::Present(p.to_string()),
            _ => PolicyFetchResult::Absent,
        },
        Err(err) => match classify_probe_error(&err) {
            ProbeErrorKind::NotFound(_) => PolicyFetchResult::Absent,
            ProbeErrorKind::Denied(c) => PolicyFetchResult::Denied(c),
            ProbeErrorKind::Unsupported(c) => PolicyFetchResult::Unsupported(c),
            ProbeErrorKind::Transient(m) => PolicyFetchResult::Error(m),
        },
    }
}

pub async fn fetch_bucket_policy_status(client: &Client, bucket: &str) -> Option<bool> {
    client
        .get_bucket_policy_status()
        .bucket(bucket)
        .send()
        .await
        .ok()
        .and_then(|out| out.policy_status().and_then(|s| s.is_public()))
}

pub async fn fetch_public_access_block(
    client: &Client,
    bucket: &str,
) -> Option<PublicAccessBlockInfo> {
    let out = client
        .get_public_access_block()
        .bucket(bucket)
        .send()
        .await
        .ok()?;
    let cfg = out.public_access_block_configuration()?;
    Some(PublicAccessBlockInfo {
        block_public_acls: cfg.block_public_acls().unwrap_or(false),
        ignore_public_acls: cfg.ignore_public_acls().unwrap_or(false),
        block_public_policy: cfg.block_public_policy().unwrap_or(false),
        restrict_public_buckets: cfg.restrict_public_buckets().unwrap_or(false),
    })
}

pub async fn inspect_bucket_policy_full(client: &Client, bucket: &str) -> BucketPolicyResponse {
    match fetch_bucket_policy(client, bucket).await {
        PolicyFetchResult::Present(raw) => {
            let parsed = serde_json::from_str::<serde_json::Value>(&raw).ok();
            let (is_public, pab) = tokio::join!(
                fetch_bucket_policy_status(client, bucket),
                fetch_public_access_block(client, bucket)
            );
            BucketPolicyResponse {
                bucket: bucket.to_string(),
                has_policy: true,
                raw_json: parsed,
                is_public,
                public_access_block: pab,
                error_if_denied: None,
            }
        }
        PolicyFetchResult::Absent => BucketPolicyResponse {
            bucket: bucket.to_string(),
            has_policy: false,
            raw_json: None,
            is_public: Some(false),
            public_access_block: fetch_public_access_block(client, bucket).await,
            error_if_denied: None,
        },
        PolicyFetchResult::Denied(code) => BucketPolicyResponse {
            bucket: bucket.to_string(),
            has_policy: false,
            raw_json: None,
            is_public: None,
            public_access_block: None,
            error_if_denied: Some(format!("S3 denied GetBucketPolicy ({code}).")),
        },
        PolicyFetchResult::Unsupported(code) => BucketPolicyResponse {
            bucket: bucket.to_string(),
            has_policy: false,
            raw_json: None,
            is_public: None,
            public_access_block: None,
            error_if_denied: Some(format!("GetBucketPolicy unsupported by provider ({code}).")),
        },
        PolicyFetchResult::Error(msg) => BucketPolicyResponse {
            bucket: bucket.to_string(),
            has_policy: false,
            raw_json: None,
            is_public: None,
            public_access_block: None,
            error_if_denied: Some(msg),
        },
    }
}

pub async fn fetch_bucket_acl(
    client: &Client,
    bucket: &str,
) -> Result<AclResponse, ProbeErrorKind> {
    match client.get_bucket_acl().bucket(bucket).send().await {
        Ok(out) => Ok(parse_bucket_acl_output(bucket, &out)),
        Err(err) => Err(classify_probe_error(&err)),
    }
}

pub async fn fetch_object_acl(
    client: &Client,
    bucket: &str,
    key: &str,
) -> Result<AclResponse, ProbeErrorKind> {
    match client.get_object_acl().bucket(bucket).key(key).send().await {
        Ok(out) => Ok(parse_object_acl_output(bucket, key, &out)),
        Err(err) => Err(classify_probe_error(&err)),
    }
}

pub async fn probe_list_buckets(client: &Client) -> CapabilityDecision {
    match client.list_buckets().send().await {
        Ok(out) => CapabilityDecision::new(
            CapabilityKey::ListBuckets,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            format!("ListBuckets succeeded ({} bucket(s)).", out.buckets().len()),
        ),
        Err(err) => decision_from_probe_err(CapabilityKey::ListBuckets, "ListBuckets", &err, false),
    }
}

pub async fn probe_head_bucket(client: &Client, bucket: &str) -> CapabilityDecision {
    match client.head_bucket().bucket(bucket).send().await {
        Ok(_) => CapabilityDecision::new(
            CapabilityKey::HeadBucket,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            format!("HeadBucket succeeded on '{bucket}'."),
        ),
        Err(err) => decision_from_probe_err(CapabilityKey::HeadBucket, "HeadBucket", &err, false),
    }
}

/// Probes `ListObjectsV2(max_keys=2)` and extracts an optional sample object key inside the prefix.
pub async fn probe_list_objects_sample(
    client: &Client,
    bucket: &str,
    effective_prefix: &str,
) -> (CapabilityDecision, Option<String>) {
    let mut req = client
        .list_objects_v2()
        .bucket(bucket)
        .delimiter("/")
        .max_keys(2);
    if !effective_prefix.is_empty() {
        req = req.prefix(effective_prefix);
    }

    match req.send().await {
        Ok(out) => {
            let sample_key = out
                .contents()
                .iter()
                .filter_map(|obj| obj.key())
                .find(|k| *k != effective_prefix && !k.ends_with('/'))
                .map(str::to_string);

            let decision = CapabilityDecision::new(
                CapabilityKey::ListObjects,
                CapabilityStatus::Allowed,
                CapabilitySource::Probe,
                format!("ListObjectsV2 succeeded on s3://{bucket}/{effective_prefix}."),
            );
            (decision, sample_key)
        }
        Err(err) => (
            decision_from_probe_err(CapabilityKey::ListObjects, "ListObjectsV2", &err, false),
            None,
        ),
    }
}

/// Probes `HeadObject` + `GetObject(Range: bytes=0-0)` to verify true object readability.
pub async fn probe_read_object(
    client: &Client,
    bucket: &str,
    sample_key: &str,
) -> CapabilityDecision {
    match client
        .head_object()
        .bucket(bucket)
        .key(sample_key)
        .send()
        .await
    {
        Ok(_) => {}
        Err(err) => {
            if let ProbeErrorKind::Denied(code) = classify_probe_error(&err) {
                return CapabilityDecision::new(
                    CapabilityKey::ReadObject,
                    CapabilityStatus::Denied,
                    CapabilitySource::Probe,
                    format!("HeadObject denied ({code}) on '{sample_key}'."),
                );
            }
        }
    }

    match client
        .get_object()
        .bucket(bucket)
        .key(sample_key)
        .range("bytes=0-0")
        .send()
        .await
    {
        Ok(_) => CapabilityDecision::new(
            CapabilityKey::ReadObject,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            format!("GetObject(Range: bytes=0-0) succeeded on '{sample_key}'."),
        ),
        Err(err) => {
            let kind = classify_probe_error(&err);
            match kind {
                // Empty 0-byte objects return 416 InvalidRange rather than 403 -> object IS readable!
                ProbeErrorKind::Transient(ref msg) if msg.contains("HTTP 416") => {
                    CapabilityDecision::new(
                        CapabilityKey::ReadObject,
                        CapabilityStatus::Allowed,
                        CapabilitySource::Probe,
                        format!("GetObject readable on empty object '{sample_key}'."),
                    )
                }
                _ => decision_from_probe_err(CapabilityKey::ReadObject, "GetObject", &err, false),
            }
        }
    }
}

pub async fn probe_object_tagging(
    client: &Client,
    bucket: &str,
    sample_key: &str,
) -> CapabilityDecision {
    match client
        .get_object_tagging()
        .bucket(bucket)
        .key(sample_key)
        .send()
        .await
    {
        Ok(_) => CapabilityDecision::new(
            CapabilityKey::ReadObjectTags,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            format!("GetObjectTagging succeeded on '{sample_key}'."),
        ),
        Err(err) => decision_from_probe_err(
            CapabilityKey::ReadObjectTags,
            "GetObjectTagging",
            &err,
            true,
        ),
    }
}

pub async fn probe_bucket_location(client: &Client, bucket: &str) -> CapabilityDecision {
    match client.get_bucket_location().bucket(bucket).send().await {
        Ok(_) => CapabilityDecision::new(
            CapabilityKey::GetBucketLocation,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            "GetBucketLocation succeeded.",
        ),
        Err(err) => decision_from_probe_err(
            CapabilityKey::GetBucketLocation,
            "GetBucketLocation",
            &err,
            false,
        ),
    }
}

pub async fn probe_bucket_versioning(client: &Client, bucket: &str) -> CapabilityDecision {
    match client.get_bucket_versioning().bucket(bucket).send().await {
        Ok(_) => CapabilityDecision::new(
            CapabilityKey::GetBucketVersioning,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            "GetBucketVersioning succeeded.",
        ),
        Err(err) => decision_from_probe_err(
            CapabilityKey::GetBucketVersioning,
            "GetBucketVersioning",
            &err,
            true,
        ),
    }
}

pub async fn probe_bucket_cors(client: &Client, bucket: &str) -> CapabilityDecision {
    match client.get_bucket_cors().bucket(bucket).send().await {
        Ok(_) => CapabilityDecision::new(
            CapabilityKey::GetBucketCors,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            "GetBucketCors succeeded.",
        ),
        Err(err) => {
            decision_from_probe_err(CapabilityKey::GetBucketCors, "GetBucketCors", &err, true)
        }
    }
}

pub async fn probe_list_multipart_uploads(client: &Client, bucket: &str) -> CapabilityDecision {
    match client
        .list_multipart_uploads()
        .bucket(bucket)
        .max_uploads(1)
        .send()
        .await
    {
        Ok(_) => CapabilityDecision::new(
            CapabilityKey::ListMultipartUploads,
            CapabilityStatus::Allowed,
            CapabilitySource::Probe,
            "ListMultipartUploads succeeded.",
        ),
        Err(err) => decision_from_probe_err(
            CapabilityKey::ListMultipartUploads,
            "ListMultipartUploads",
            &err,
            false,
        ),
    }
}

/// Opt-in non-committing write probe: initiates a multipart upload and immediately aborts it.
pub async fn run_opt_in_write_probe(
    client: &Client,
    bucket: &str,
    effective_prefix: &str,
) -> (CapabilityDecision, CapabilityDecision) {
    let probe_key = format!("{effective_prefix}.s3nav-perm-probe-{}", Uuid::new_v4());

    match client
        .create_multipart_upload()
        .bucket(bucket)
        .key(&probe_key)
        .send()
        .await
    {
        Ok(out) => {
            let Some(upload_id) = out.upload_id().map(str::to_string) else {
                return (
                    CapabilityDecision::new(
                        CapabilityKey::WriteObject,
                        CapabilityStatus::Allowed,
                        CapabilitySource::WriteProbe,
                        "CreateMultipartUpload succeeded without upload_id.",
                    ),
                    CapabilityDecision::new(
                        CapabilityKey::AbortMultipartUpload,
                        CapabilityStatus::Unknown,
                        CapabilitySource::WriteProbe,
                        "No upload_id returned to probe AbortMultipartUpload.",
                    ),
                );
            };

            let abort_decision = match client
                .abort_multipart_upload()
                .bucket(bucket)
                .key(&probe_key)
                .upload_id(&upload_id)
                .send()
                .await
            {
                Ok(_) => CapabilityDecision::new(
                    CapabilityKey::AbortMultipartUpload,
                    CapabilityStatus::Allowed,
                    CapabilitySource::WriteProbe,
                    "CreateMultipartUpload + AbortMultipartUpload succeeded cleanly (zero objects committed).",
                ),
                Err(abort_err) => match classify_probe_error(&abort_err) {
                    ProbeErrorKind::Denied(code) => CapabilityDecision::new(
                        CapabilityKey::AbortMultipartUpload,
                        CapabilityStatus::Denied,
                        CapabilitySource::WriteProbe,
                        format!("AbortMultipartUpload denied ({code})."),
                    ),
                    ProbeErrorKind::Unsupported(code) => CapabilityDecision::new(
                        CapabilityKey::AbortMultipartUpload,
                        CapabilityStatus::Unsupported,
                        CapabilitySource::WriteProbe,
                        format!("AbortMultipartUpload unsupported ({code})."),
                    ),
                    ProbeErrorKind::NotFound(_) => CapabilityDecision::new(
                        CapabilityKey::AbortMultipartUpload,
                        CapabilityStatus::Allowed,
                        CapabilitySource::WriteProbe,
                        "Probe upload already cleaned up.",
                    ),
                    ProbeErrorKind::Transient(msg) => CapabilityDecision::new(
                        CapabilityKey::AbortMultipartUpload,
                        CapabilityStatus::Unknown,
                        CapabilitySource::WriteProbe,
                        format!("AbortMultipartUpload failed transiently: {msg}"),
                    ),
                },
            };

            let write_decision = CapabilityDecision::new(
                CapabilityKey::WriteObject,
                CapabilityStatus::Allowed,
                CapabilitySource::WriteProbe,
                "Opt-in multipart write probe succeeded and was immediately aborted.",
            );
            (write_decision, abort_decision)
        }
        Err(err) => {
            let kind = classify_probe_error(&err);
            let write_decision = match kind {
                ProbeErrorKind::Denied(code) => CapabilityDecision::new(
                    CapabilityKey::WriteObject,
                    CapabilityStatus::Denied,
                    CapabilitySource::WriteProbe,
                    format!("CreateMultipartUpload denied ({code})."),
                ),
                ProbeErrorKind::Unsupported(code) => CapabilityDecision::new(
                    CapabilityKey::WriteObject,
                    CapabilityStatus::Unknown,
                    CapabilitySource::WriteProbe,
                    format!(
                        "Multipart upload unsupported by provider ({code}); write permission remains unknown."
                    ),
                ),
                ProbeErrorKind::NotFound(code) => CapabilityDecision::new(
                    CapabilityKey::WriteObject,
                    CapabilityStatus::Denied,
                    CapabilitySource::WriteProbe,
                    format!("Target bucket not found ({code})."),
                ),
                ProbeErrorKind::Transient(msg) => CapabilityDecision::new(
                    CapabilityKey::WriteObject,
                    CapabilityStatus::Unknown,
                    CapabilitySource::WriteProbe,
                    format!("Write probe failed transiently: {msg}"),
                ),
            };
            let abort_decision = CapabilityDecision::new(
                CapabilityKey::AbortMultipartUpload,
                if write_decision.status == CapabilityStatus::Denied {
                    CapabilityStatus::Denied
                } else {
                    CapabilityStatus::Unknown
                },
                CapabilitySource::WriteProbe,
                "AbortMultipartUpload skipped because CreateMultipartUpload did not succeed.",
            );
            (write_decision, abort_decision)
        }
    }
}

fn decision_from_probe_err<E>(
    cap: CapabilityKey,
    op_name: &str,
    err: &SdkError<E>,
    not_found_means_allowed: bool,
) -> CapabilityDecision
where
    E: ProvideErrorMetadata + std::fmt::Debug,
{
    match classify_probe_error(err) {
        ProbeErrorKind::Denied(code) => CapabilityDecision::new(
            cap,
            CapabilityStatus::Denied,
            CapabilitySource::Probe,
            format!("{op_name} denied by S3 ({code})."),
        ),
        ProbeErrorKind::Unsupported(code) => CapabilityDecision::new(
            cap,
            CapabilityStatus::Unsupported,
            CapabilitySource::Probe,
            format!("{op_name} unsupported by provider ({code})."),
        ),
        ProbeErrorKind::NotFound(code) => {
            if not_found_means_allowed {
                CapabilityDecision::new(
                    cap,
                    CapabilityStatus::Allowed,
                    CapabilitySource::Probe,
                    format!("{op_name} permitted (no resource configured: {code})."),
                )
            } else {
                CapabilityDecision::new(
                    cap,
                    CapabilityStatus::Unknown,
                    CapabilitySource::Probe,
                    format!("{op_name} returned {code}."),
                )
            }
        }
        ProbeErrorKind::Transient(msg) => CapabilityDecision::new(
            cap,
            CapabilityStatus::Unknown,
            CapabilitySource::Probe,
            format!("{op_name} inconclusive: {msg}"),
        ),
    }
}
