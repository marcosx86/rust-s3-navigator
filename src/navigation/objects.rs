use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use aws_sdk_s3::Client;
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{
    CompletedMultipartUpload, CompletedPart, Delete, ObjectIdentifier, Tag, Tagging,
};
use aws_smithy_types::error::metadata::ProvideErrorMetadata;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{Duration as ChronoDuration, Utc};
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_range_header::parse_range_header;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio_util::io::ReaderStream;

use crate::config::EffectiveProfile;
use crate::error::AppError;
use crate::navigation::indexer::{NavigationService, aws_dt_to_chrono, strip_etag_quotes};
use crate::navigation::types::{
    BatchDeleteError, CopyObjectRequest, CreateFolderRequest, CreateFolderResponse,
    DeleteBatchRequest, DeleteBatchResponse, MoveObjectRequest, MultipartCompleteRequest,
    MultipartCompleteResponse, MultipartInitiateRequest, MultipartInitiateResponse,
    MultipartPartResponse, ObjectMetadataResponse, ObjectMutationResponse, ObjectTag,
    ObjectTagsPayload, PresignMethod, PresignRequest, PresignResponse, UploadObjectResponse,
    classify_media_kind,
};
use crate::permissions::CapabilityKey;
use crate::permissions::probes::{ProbeErrorKind, classify_probe_error};

const MAX_CHUNKED_UPLOAD_FALLBACK_BYTES: usize = 64 * 1024 * 1024;
const MIN_MULTIPART_PART_BYTES: u64 = 5 * 1024 * 1024;

/// Characters preserved unencoded in `x-amz-copy-source` (`A-Z a-z 0-9 - _ . ~ /`).
const COPY_SOURCE_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

/// Characters preserved unencoded in RFC 5987 `filename*` attribute values.
const RFC5987_ATTR_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Target coordinates for uploading a single multipart part.
#[derive(Debug, Clone, Copy)]
pub struct MultipartPartTarget<'a> {
    pub upload_id: &'a str,
    pub part_number: i32,
    pub key: &'a str,
}

impl NavigationService {
    /// Creates an S3 folder marker (`<effective_prefix><name>/`) gated by `write_object`.
    pub async fn create_folder(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        req: CreateFolderRequest,
    ) -> Result<CreateFolderResponse, AppError> {
        let name = req.name.trim();
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
        {
            return Err(AppError::validation(
                "Folder name must be non-empty and cannot contain '/', '\\', or '..'.",
            ));
        }

        let (effective_prefix, _) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                req.prefix.as_deref(),
                false,
                CapabilityKey::WriteObject,
            )
            .await?;

        let folder_key = format!("{effective_prefix}{name}/");
        let client = self.s3.get_or_build(profile).await?;

        if let Err(err) = client
            .put_object()
            .bucket(bucket)
            .key(&folder_key)
            .content_length(0)
            .body(ByteStream::from_static(b""))
            .send()
            .await
        {
            return Err(self
                .map_op_error(
                    profile,
                    bucket,
                    &effective_prefix,
                    CapabilityKey::WriteObject,
                    "create_folder",
                    &folder_key,
                    &err,
                )
                .await);
        }

        self.invalidate_prefix(profile, bucket, &effective_prefix)
            .await;

        Ok(CreateFolderResponse {
            key: folder_key,
            effective_prefix,
        })
    }

    /// Reads object metadata via `HeadObject` gated by `read_object`.
    pub async fn get_object_metadata(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
    ) -> Result<ObjectMetadataResponse, AppError> {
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
        let out = match client.head_object().bucket(bucket).key(&key).send().await {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::ReadObject,
                        "get_object_metadata",
                        &key,
                        &err,
                    )
                    .await);
            }
        };

        let content_type = out.content_type().map(str::to_string);
        let media_kind = classify_media_kind(&key, content_type.as_deref());
        let user_metadata = out
            .metadata()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();

        Ok(ObjectMetadataResponse {
            bucket: bucket.to_string(),
            key,
            size: out.content_length().unwrap_or(0).max(0) as u64,
            etag: out.e_tag().map(strip_etag_quotes),
            content_type,
            last_modified: out.last_modified().and_then(aws_dt_to_chrono),
            storage_class: out.storage_class().map(|s| s.as_str().to_string()),
            version_id: out.version_id().map(str::to_string),
            cache_control: out.cache_control().map(str::to_string),
            user_metadata,
            media_kind,
        })
    }

    /// Streams object download with RFC 5987 `Content-Disposition: attachment` and HTTP `Range` support.
    pub async fn download_object(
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

        let range_header_val = req_headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut get_req = client.get_object().bucket(bucket).key(&key);
        let mut is_ranged = false;

        if let Some(range_raw) = range_header_val {
            let head = match client.head_object().bucket(bucket).key(&key).send().await {
                Ok(h) => h,
                Err(err) => {
                    return Err(self
                        .map_op_error(
                            profile,
                            bucket,
                            &effective_prefix,
                            CapabilityKey::ReadObject,
                            "download_object",
                            &key,
                            &err,
                        )
                        .await);
                }
            };
            let total_size = head.content_length().unwrap_or(0).max(0) as u64;
            let parsed_ranges = parse_range_header(range_raw).map_err(|_| {
                AppError::s3_invalid_range(format!("Malformed Range header '{range_raw}'."))
            })?;
            let ranges = parsed_ranges.validate(total_size).map_err(|_| {
                AppError::s3_invalid_range(format!(
                    "Range '{range_raw}' is not satisfiable for object size {total_size}."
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
                    .map_op_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::ReadObject,
                        "download_object",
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

        let filename = key
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("download");
        let disposition = format_attachment_disposition(filename);

        let mut headers = HeaderMap::new();
        if let Ok(val) = HeaderValue::from_str(&disposition) {
            headers.insert(header::CONTENT_DISPOSITION, val);
        }
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));

        let ct = out.content_type().unwrap_or("application/octet-stream");
        if let Ok(val) = HeaderValue::from_str(ct) {
            headers.insert(header::CONTENT_TYPE, val);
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
        if let Some(etag) = out.e_tag()
            && let Ok(val) = HeaderValue::from_str(etag)
        {
            headers.insert(header::ETAG, val);
        }

        let stream = ReaderStream::new(out.body.into_async_read());
        Ok((status, headers, Body::from_stream(stream)).into_response())
    }

    /// Uploads a single object streaming body directly to S3 `PutObject`.
    pub async fn upload_object(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        req_headers: &HeaderMap,
        body: Body,
    ) -> Result<UploadObjectResponse, AppError> {
        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::WriteObject,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let content_type = req_headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let user_meta = extract_user_metadata_headers(req_headers);
        let (byte_stream, content_len) = prepare_upload_stream(profile, req_headers, body).await?;

        let client = self.s3.get_or_build(profile).await?;
        let mut req = client
            .put_object()
            .bucket(bucket)
            .key(&key)
            .body(byte_stream);
        if let Some(len) = content_len {
            req = req.content_length(len as i64);
        }
        if let Some(ref ct) = content_type {
            req = req.content_type(ct);
        }
        for (mk, mv) in user_meta {
            req = req.metadata(mk, mv);
        }

        let out = match req.send().await {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::WriteObject,
                        "upload_object",
                        &key,
                        &err,
                    )
                    .await);
            }
        };

        self.invalidate_for_key(profile, bucket, &key).await;

        Ok(UploadObjectResponse {
            bucket: bucket.to_string(),
            key,
            etag: out.e_tag().map(strip_etag_quotes),
            version_id: out.version_id().map(str::to_string),
            size: content_len,
        })
    }

    pub async fn initiate_multipart(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        req: MultipartInitiateRequest,
    ) -> Result<MultipartInitiateResponse, AppError> {
        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::WriteObject,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let client = self.s3.get_or_build(profile).await?;
        let mut builder = client.create_multipart_upload().bucket(bucket).key(&key);
        if let Some(ref ct) = req.content_type {
            builder = builder.content_type(ct);
        }
        if let Some(meta) = req.user_metadata {
            for (k, v) in meta {
                builder = builder.metadata(k, v);
            }
        }

        let out = match builder.send().await {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::WriteObject,
                        "initiate_multipart",
                        &key,
                        &err,
                    )
                    .await);
            }
        };

        let upload_id = out
            .upload_id()
            .ok_or_else(|| AppError::internal("S3 CreateMultipartUpload returned no upload_id."))?
            .to_string();

        Ok(MultipartInitiateResponse {
            upload_id,
            key,
            min_part_size_bytes: MIN_MULTIPART_PART_BYTES,
        })
    }

    pub async fn upload_multipart_part(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        target: MultipartPartTarget<'_>,
        req_headers: &HeaderMap,
        body: Body,
    ) -> Result<MultipartPartResponse, AppError> {
        if !(1..=10_000).contains(&target.part_number) {
            return Err(AppError::validation(
                "part_number must be between 1 and 10000.",
            ));
        }

        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(target.key),
                true,
                CapabilityKey::WriteObject,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let (byte_stream, content_len) = prepare_upload_stream(profile, req_headers, body).await?;
        let client = self.s3.get_or_build(profile).await?;

        let mut req = client
            .upload_part()
            .bucket(bucket)
            .key(&key)
            .upload_id(target.upload_id)
            .part_number(target.part_number)
            .body(byte_stream);
        if let Some(len) = content_len {
            req = req.content_length(len as i64);
        }

        let out = match req.send().await {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::WriteObject,
                        "upload_multipart_part",
                        &key,
                        &err,
                    )
                    .await);
            }
        };

        let etag = out
            .e_tag()
            .map(strip_etag_quotes)
            .ok_or_else(|| AppError::internal("S3 UploadPart returned no ETag."))?;

        Ok(MultipartPartResponse {
            part_number: target.part_number,
            etag,
        })
    }

    pub async fn complete_multipart(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        upload_id: &str,
        raw_key: &str,
        req: MultipartCompleteRequest,
    ) -> Result<MultipartCompleteResponse, AppError> {
        if req.parts.is_empty() {
            return Err(AppError::validation(
                "Multipart completion requires at least one part.",
            ));
        }

        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::WriteObject,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let mut parts_sorted = req.parts;
        parts_sorted.sort_by_key(|p| p.part_number);
        let completed_parts: Vec<CompletedPart> = parts_sorted
            .into_iter()
            .map(|p| {
                CompletedPart::builder()
                    .part_number(p.part_number)
                    .e_tag(format!("\"{}\"", p.etag.trim_matches('"')))
                    .build()
            })
            .collect();

        let completed = CompletedMultipartUpload::builder()
            .set_parts(Some(completed_parts))
            .build();

        let client = self.s3.get_or_build(profile).await?;
        let out = match client
            .complete_multipart_upload()
            .bucket(bucket)
            .key(&key)
            .upload_id(upload_id)
            .multipart_upload(completed)
            .send()
            .await
        {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::WriteObject,
                        "complete_multipart",
                        &key,
                        &err,
                    )
                    .await);
            }
        };

        self.invalidate_for_key(profile, bucket, &key).await;

        Ok(MultipartCompleteResponse {
            bucket: bucket.to_string(),
            key,
            etag: out.e_tag().map(strip_etag_quotes),
            version_id: out.version_id().map(str::to_string),
        })
    }

    pub async fn abort_multipart(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        upload_id: &str,
        raw_key: &str,
    ) -> Result<(), AppError> {
        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::AbortMultipartUpload,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let client = self.s3.get_or_build(profile).await?;
        if let Err(err) = client
            .abort_multipart_upload()
            .bucket(bucket)
            .key(&key)
            .upload_id(upload_id)
            .send()
            .await
        {
            return Err(self
                .map_op_error(
                    profile,
                    bucket,
                    &effective_prefix,
                    CapabilityKey::AbortMultipartUpload,
                    "abort_multipart",
                    &key,
                    &err,
                )
                .await);
        }

        Ok(())
    }

    pub async fn copy_object(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        req: CopyObjectRequest,
    ) -> Result<ObjectMutationResponse, AppError> {
        let source_bucket = req.source_bucket.as_deref().unwrap_or(bucket);
        let (_src_prefix, src_key_opt) = self
            .permissions
            .require_capability(
                profile,
                source_bucket,
                Some(&req.source_key),
                true,
                CapabilityKey::ReadObject,
            )
            .await?;
        let src_key = src_key_opt.ok_or_else(|| AppError::validation("source_key is required."))?;

        let (dst_prefix, dst_key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(&req.destination_key),
                true,
                CapabilityKey::WriteObject,
            )
            .await?;
        let dst_key =
            dst_key_opt.ok_or_else(|| AppError::validation("destination_key is required."))?;

        let client = self.s3.get_or_build(profile).await?;
        if !req.overwrite && object_exists(&client, bucket, &dst_key).await? {
            return Err(AppError::s3_conflict(
                format!("s3://{bucket}/{dst_key}"),
                format!("Destination object '{dst_key}' already exists and overwrite is false."),
            ));
        }

        let copy_source = encode_copy_source(source_bucket, &src_key);
        let out = match client
            .copy_object()
            .bucket(bucket)
            .key(&dst_key)
            .copy_source(copy_source)
            .send()
            .await
        {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &dst_prefix,
                        CapabilityKey::WriteObject,
                        "copy_object",
                        &dst_key,
                        &err,
                    )
                    .await);
            }
        };

        self.invalidate_for_key(profile, bucket, &dst_key).await;

        Ok(ObjectMutationResponse {
            bucket: bucket.to_string(),
            source_key: Some(src_key),
            destination_key: dst_key,
            etag: out
                .copy_object_result()
                .and_then(|r| r.e_tag().map(strip_etag_quotes)),
        })
    }

    pub async fn move_object(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        req: MoveObjectRequest,
    ) -> Result<ObjectMutationResponse, AppError> {
        let (src_prefix, src_key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(&req.source_key),
                true,
                CapabilityKey::RenameOrMove,
            )
            .await?;
        let src_key = src_key_opt.ok_or_else(|| AppError::validation("source_key is required."))?;

        let (dst_prefix, dst_key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(&req.destination_key),
                true,
                CapabilityKey::RenameOrMove,
            )
            .await?;
        let dst_key =
            dst_key_opt.ok_or_else(|| AppError::validation("destination_key is required."))?;

        if src_key == dst_key {
            return Err(AppError::validation(
                "source_key and destination_key cannot be identical.",
            ));
        }

        let client = self.s3.get_or_build(profile).await?;
        if !req.overwrite && object_exists(&client, bucket, &dst_key).await? {
            return Err(AppError::s3_conflict(
                format!("s3://{bucket}/{dst_key}"),
                format!("Destination object '{dst_key}' already exists and overwrite is false."),
            ));
        }

        let copy_source = encode_copy_source(bucket, &src_key);
        let copy_out = match client
            .copy_object()
            .bucket(bucket)
            .key(&dst_key)
            .copy_source(copy_source)
            .send()
            .await
        {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &dst_prefix,
                        CapabilityKey::WriteObject,
                        "move_object",
                        &dst_key,
                        &err,
                    )
                    .await);
            }
        };

        // Verify destination exists before removing source object.
        if let Err(err) = client
            .head_object()
            .bucket(bucket)
            .key(&dst_key)
            .send()
            .await
        {
            return Err(self
                .map_op_error(
                    profile,
                    bucket,
                    &dst_prefix,
                    CapabilityKey::ReadObject,
                    "move_verify_destination",
                    &dst_key,
                    &err,
                )
                .await);
        }

        if let Err(err) = client
            .delete_object()
            .bucket(bucket)
            .key(&src_key)
            .send()
            .await
        {
            return Err(self
                .map_op_error(
                    profile,
                    bucket,
                    &src_prefix,
                    CapabilityKey::DeleteObject,
                    "move_delete_source",
                    &src_key,
                    &err,
                )
                .await);
        }

        self.invalidate_for_key(profile, bucket, &src_key).await;
        self.invalidate_for_key(profile, bucket, &dst_key).await;

        Ok(ObjectMutationResponse {
            bucket: bucket.to_string(),
            source_key: Some(src_key),
            destination_key: dst_key,
            etag: copy_out
                .copy_object_result()
                .and_then(|r| r.e_tag().map(strip_etag_quotes)),
        })
    }

    pub async fn delete_object(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
    ) -> Result<(), AppError> {
        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::DeleteObject,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let client = self.s3.get_or_build(profile).await?;
        if let Err(err) = client.delete_object().bucket(bucket).key(&key).send().await {
            return Err(self
                .map_op_error(
                    profile,
                    bucket,
                    &effective_prefix,
                    CapabilityKey::DeleteObject,
                    "delete_object",
                    &key,
                    &err,
                )
                .await);
        }

        self.invalidate_for_key(profile, bucket, &key).await;
        Ok(())
    }

    pub async fn delete_batch(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        req: DeleteBatchRequest,
    ) -> Result<DeleteBatchResponse, AppError> {
        if req.keys.is_empty() && req.recursive_prefix.is_none() {
            return Err(AppError::validation(
                "Provide either non-empty keys or recursive_prefix.",
            ));
        }

        let mut all_keys = Vec::new();
        let mut affected_prefixes = Vec::new();

        for raw_key in &req.keys {
            let (p, k_opt) = self
                .permissions
                .require_capability(
                    profile,
                    bucket,
                    Some(raw_key),
                    true,
                    CapabilityKey::DeleteObject,
                )
                .await?;
            if let Some(k) = k_opt {
                all_keys.push(k);
                affected_prefixes.push(p);
            }
        }

        let client = self.s3.get_or_build(profile).await?;

        if let Some(ref rp) = req.recursive_prefix {
            if req.confirm_prefix.as_deref() != Some(rp.as_str()) {
                return Err(AppError::validation(
                    "Recursive prefix deletion requires confirm_prefix to match recursive_prefix exactly.",
                ));
            }
            let (effective_rp, _) = self
                .permissions
                .require_capability(
                    profile,
                    bucket,
                    Some(rp),
                    false,
                    CapabilityKey::DeleteObject,
                )
                .await?;
            affected_prefixes.push(effective_rp.clone());

            let mut tok: Option<String> = None;
            loop {
                let mut list_req = client.list_objects_v2().bucket(bucket).max_keys(1000);
                if !effective_rp.is_empty() {
                    list_req = list_req.prefix(&effective_rp);
                }
                if let Some(ref t) = tok {
                    list_req = list_req.continuation_token(t);
                }
                let out = list_req.send().await.map_err(|err| {
                    AppError::s3_unreachable(format!(
                        "Failed listing prefix for batch delete: {err:?}"
                    ))
                })?;
                for obj in out.contents() {
                    if let Some(k) = obj.key() {
                        all_keys.push(k.to_string());
                    }
                }
                if !out.is_truncated().unwrap_or(false) {
                    break;
                }
                tok = out.next_continuation_token().map(str::to_string);
                if tok.is_none() {
                    break;
                }
            }
        }

        // Deduplicate keys cleanly
        all_keys.sort();
        all_keys.dedup();

        let mut deleted = Vec::new();
        let mut errors = Vec::new();

        for chunk in all_keys.chunks(1000) {
            let objs: Vec<ObjectIdentifier> = chunk
                .iter()
                .filter_map(|k| ObjectIdentifier::builder().key(k).build().ok())
                .collect();
            let delete_payload =
                Delete::builder()
                    .set_objects(Some(objs))
                    .build()
                    .map_err(|err| {
                        AppError::internal(format!("Failed to build Delete payload: {err}"))
                    })?;

            let out = match client
                .delete_objects()
                .bucket(bucket)
                .delete(delete_payload)
                .send()
                .await
            {
                Ok(o) => o,
                Err(err) => {
                    let prefix_hint = affected_prefixes.first().map(String::as_str).unwrap_or("");
                    return Err(self
                        .map_op_error(
                            profile,
                            bucket,
                            prefix_hint,
                            CapabilityKey::DeleteObject,
                            "delete_batch",
                            prefix_hint,
                            &err,
                        )
                        .await);
                }
            };

            for d in out.deleted() {
                if let Some(k) = d.key() {
                    deleted.push(k.to_string());
                }
            }
            for e in out.errors() {
                errors.push(BatchDeleteError {
                    key: e.key().unwrap_or("").to_string(),
                    code: e.code().unwrap_or("DeleteError").to_string(),
                    message: e.message().unwrap_or("Failed to delete object").to_string(),
                });
            }
        }

        for p in affected_prefixes {
            self.invalidate_prefix(profile, bucket, &p).await;
        }
        for k in &deleted {
            self.invalidate_for_key(profile, bucket, k).await;
        }

        Ok(DeleteBatchResponse { deleted, errors })
    }

    pub async fn get_object_tags(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
    ) -> Result<ObjectTagsPayload, AppError> {
        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::ReadObjectTags,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let client = self.s3.get_or_build(profile).await?;
        let out = match client
            .get_object_tagging()
            .bucket(bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(o) => o,
            Err(err) => {
                return Err(self
                    .map_op_error(
                        profile,
                        bucket,
                        &effective_prefix,
                        CapabilityKey::ReadObjectTags,
                        "get_object_tags",
                        &key,
                        &err,
                    )
                    .await);
            }
        };

        let tags = out
            .tag_set()
            .iter()
            .map(|t| ObjectTag {
                key: t.key().to_string(),
                value: t.value().to_string(),
            })
            .collect();

        Ok(ObjectTagsPayload { tags })
    }

    pub async fn put_object_tags(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        raw_key: &str,
        payload: ObjectTagsPayload,
    ) -> Result<ObjectTagsPayload, AppError> {
        if payload.tags.len() > 10 {
            return Err(AppError::validation(
                "S3 allows at most 10 tags per object.",
            ));
        }
        for t in &payload.tags {
            if t.key.is_empty() || t.key.len() > 128 {
                return Err(AppError::validation(
                    "Tag key length must be between 1 and 128 characters.",
                ));
            }
            if t.value.len() > 256 {
                return Err(AppError::validation(
                    "Tag value length must be <= 256 characters.",
                ));
            }
        }

        let (effective_prefix, key_opt) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                Some(raw_key),
                true,
                CapabilityKey::WriteObjectTags,
            )
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        let s3_tags: Vec<Tag> = payload
            .tags
            .iter()
            .map(|t| {
                Tag::builder()
                    .key(&t.key)
                    .value(&t.value)
                    .build()
                    .map_err(|e| AppError::validation(format!("Invalid tag '{}': {e}", t.key)))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let tagging = Tagging::builder()
            .set_tag_set(Some(s3_tags))
            .build()
            .map_err(|e| AppError::validation(format!("Invalid tagging set: {e}")))?;

        let client = self.s3.get_or_build(profile).await?;
        if let Err(err) = client
            .put_object_tagging()
            .bucket(bucket)
            .key(&key)
            .tagging(tagging)
            .send()
            .await
        {
            return Err(self
                .map_op_error(
                    profile,
                    bucket,
                    &effective_prefix,
                    CapabilityKey::WriteObjectTags,
                    "put_object_tags",
                    &key,
                    &err,
                )
                .await);
        }

        Ok(payload)
    }

    pub async fn presign_object(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        req: PresignRequest,
    ) -> Result<PresignResponse, AppError> {
        let cap = match req.method {
            PresignMethod::Get => CapabilityKey::PresignGet,
            PresignMethod::Put => CapabilityKey::PresignPut,
        };
        let (_, key_opt) = self
            .permissions
            .require_capability(profile, bucket, Some(&req.key), true, cap)
            .await?;
        let key = key_opt.ok_or_else(|| AppError::validation("Object key is required."))?;

        if profile.stored.anonymous {
            return Err(AppError::s3_access_denied(
                cap.as_str(),
                format!("s3://{bucket}/{key}"),
                "Presigned URLs cannot be generated for anonymous profiles.",
            ));
        }

        let max_ttl = profile.stored.presign_ttl_secs;
        let requested = req.expires_in_secs.unwrap_or(max_ttl);
        let ttl_secs = requested.clamp(60, max_ttl);

        let presign_cfg = PresigningConfig::expires_in(std::time::Duration::from_secs(ttl_secs))
            .map_err(|e| AppError::validation(format!("Invalid presign duration: {e}")))?;

        let client = self.s3.get_or_build(profile).await?;
        let presigned = match req.method {
            PresignMethod::Get => client
                .get_object()
                .bucket(bucket)
                .key(&key)
                .presigned(presign_cfg)
                .await
                .map_err(|e| AppError::internal(format!("Failed to presign GET request: {e}")))?,
            PresignMethod::Put => client
                .put_object()
                .bucket(bucket)
                .key(&key)
                .presigned(presign_cfg)
                .await
                .map_err(|e| AppError::internal(format!("Failed to presign PUT request: {e}")))?,
        };

        Ok(PresignResponse {
            url: presigned.uri().to_string(),
            method: req.method,
            expires_in_secs: ttl_secs,
            expires_at: Utc::now() + ChronoDuration::seconds(ttl_secs as i64),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn record_and_map_err<E>(
        &self,
        _profile: &EffectiveProfile,
        bucket: &str,
        _effective_prefix: &str,
        _cap: CapabilityKey,
        action: &str,
        key: &str,
        err: &SdkError<E>,
    ) -> AppError
    where
        E: ProvideErrorMetadata + std::fmt::Debug,
    {
        match classify_probe_error(err) {
            ProbeErrorKind::Denied(code) => AppError::s3_access_denied(
                action,
                format!("s3://{bucket}/{key}"),
                format!("S3 denied {action} ({code})."),
            ),
            ProbeErrorKind::NotFound(code) => AppError::s3_not_found(
                format!("s3://{bucket}/{key}"),
                format!("S3 object or bucket not found ({code})."),
            ),
            ProbeErrorKind::Unsupported(code) => {
                AppError::validation(format!("{action} unsupported by S3 provider ({code})."))
            }
            ProbeErrorKind::Transient(msg) => {
                if msg.contains("timed out") {
                    AppError::s3_timeout(msg)
                } else {
                    AppError::s3_unreachable(msg)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn map_op_error<E>(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        cap: CapabilityKey,
        action: &str,
        key: &str,
        err: &SdkError<E>,
    ) -> AppError
    where
        E: ProvideErrorMetadata + std::fmt::Debug,
    {
        let mapped =
            self.record_and_map_err(profile, bucket, effective_prefix, cap, action, key, err);
        if matches!(classify_probe_error(err), ProbeErrorKind::Denied(_)) {
            self.permissions
                .record_observed_denial(
                    profile,
                    bucket,
                    effective_prefix,
                    cap,
                    mapped.message.clone(),
                )
                .await;
        }
        mapped
    }
}

async fn object_exists(client: &Client, bucket: &str, key: &str) -> Result<bool, AppError> {
    match client.head_object().bucket(bucket).key(key).send().await {
        Ok(_) => Ok(true),
        Err(err) => match classify_probe_error(&err) {
            ProbeErrorKind::NotFound(_) => Ok(false),
            ProbeErrorKind::Denied(code) => Err(AppError::s3_access_denied(
                "read_object",
                format!("s3://{bucket}/{key}"),
                format!("S3 denied destination check ({code})."),
            )),
            ProbeErrorKind::Transient(msg) => Err(AppError::s3_unreachable(msg)),
            ProbeErrorKind::Unsupported(_) => Ok(false),
        },
    }
}

async fn prepare_upload_stream(
    profile: &EffectiveProfile,
    req_headers: &HeaderMap,
    body: Body,
) -> Result<(ByteStream, Option<u64>), AppError> {
    let content_length = req_headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let is_https = profile
        .stored
        .endpoint_url
        .as_deref()
        .is_none_or(|url| url.starts_with("https://"));

    // Stream directly over HTTPS when Content-Length is known; buffer bounded payload for chunked
    // requests without Content-Length or plain HTTP endpoints to ensure deterministic SigV4 framing.
    if is_https && let Some(len) = content_length {
        return Ok((
            ByteStream::from_body_1_x(SyncBody(Mutex::new(body))),
            Some(len),
        ));
    }

    let collected = to_bytes(body, MAX_CHUNKED_UPLOAD_FALLBACK_BYTES)
        .await
        .map_err(|err| AppError::validation(format!("Failed reading upload body: {err}")))?;
    let len = collected.len() as u64;
    Ok((ByteStream::from(collected), Some(len)))
}

struct SyncBody(Mutex<Body>);

impl HttpBody for SyncBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let inner = self
            .get_mut()
            .0
            .get_mut()
            .expect("exclusive SyncBody access");
        Pin::new(inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.lock().map(|b| b.is_end_stream()).unwrap_or(false)
    }

    fn size_hint(&self) -> SizeHint {
        self.0.lock().map(|b| b.size_hint()).unwrap_or_default()
    }
}

fn extract_user_metadata_headers(req_headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut meta = BTreeMap::new();
    for (name, val) in req_headers {
        let lower = name.as_str().to_ascii_lowercase();
        if let Some(stripped) = lower.strip_prefix("x-s3nav-meta-")
            && !stripped.is_empty()
            && let Ok(v) = val.to_str()
        {
            meta.insert(stripped.to_string(), v.to_string());
        }
    }
    meta
}

fn format_attachment_disposition(filename: &str) -> String {
    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(filename, RFC5987_ATTR_SET).to_string();
    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

fn encode_copy_source(bucket: &str, key: &str) -> String {
    let clean_key = key.trim_start_matches('/');
    let encoded_key = utf8_percent_encode(clean_key, COPY_SOURCE_ENCODE_SET).to_string();
    format!("{bucket}/{encoded_key}")
}
