use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use moka::future::Cache;
use serde_json::json;

use crate::config::EffectiveProfile;
use crate::error::AppError;
use crate::permissions::acl_eval::evaluate_acl_grants;
use crate::permissions::policy_eval::{PolicyEvalContext, PolicyVerdict, evaluate_bucket_policy};
use crate::permissions::probes::{
    PolicyFetchResult, ProbeErrorKind, fetch_bucket_acl, fetch_bucket_policy, fetch_object_acl,
    inspect_bucket_policy_full, probe_bucket_cors, probe_bucket_location, probe_bucket_versioning,
    probe_head_bucket, probe_list_buckets, probe_list_multipart_uploads, probe_list_objects_sample,
    probe_object_tagging, probe_read_object, run_opt_in_write_probe,
};
use crate::permissions::types::{
    AclResponse, BucketPermissionReport, BucketPolicyResponse, CapabilityDecision, CapabilityKey,
    CapabilitySource, CapabilityStatus, ServicePermissionReport, compute_summary_badge,
    enforce_root_prefix_scope, recompute_derived_capabilities,
};
use crate::s3::S3ClientFactory;

type BucketCacheKey = (String, u64, String, String);
type DenialCacheKey = (String, u64, String, String, CapabilityKey);

/// Multi-layer S3 permission evaluation, caching, passive learning, and enforcement engine.
#[derive(Clone)]
pub struct PermissionEngine {
    s3: Arc<S3ClientFactory>,
    service_cache: Cache<(String, u64), ServicePermissionReport>,
    bucket_cache: Cache<BucketCacheKey, BucketPermissionReport>,
    observed_denials: Cache<DenialCacheKey, CapabilityDecision>,
}

impl std::fmt::Debug for PermissionEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermissionEngine").finish_non_exhaustive()
    }
}

impl PermissionEngine {
    pub fn new(s3: Arc<S3ClientFactory>, ttl_secs: u64) -> Self {
        let ttl = Duration::from_secs(ttl_secs);
        Self {
            s3,
            service_cache: Cache::builder().max_capacity(256).time_to_live(ttl).build(),
            bucket_cache: Cache::builder()
                .max_capacity(2048)
                .time_to_live(ttl)
                .build(),
            observed_denials: Cache::builder()
                .max_capacity(8192)
                .time_to_live(ttl)
                .build(),
        }
    }

    pub async fn evaluate_service_permissions(
        &self,
        profile: &EffectiveProfile,
        force_refresh: bool,
    ) -> Result<ServicePermissionReport, AppError> {
        let cache_key = (profile.stored.id.clone(), profile.revision);
        if !force_refresh && let Some(cached) = self.service_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let client = self.s3.get_or_build(profile).await?;
        let mut caps = BTreeMap::new();
        let mut notes = Vec::new();

        let list_buckets = if profile.stored.anonymous {
            notes.push(
                "Anonymous profile cannot call ListBuckets; navigate via default_bucket or manual bucket input."
                    .to_string(),
            );
            CapabilityDecision::new(
                CapabilityKey::ListBuckets,
                CapabilityStatus::Denied,
                CapabilitySource::DefaultAnonymous,
                "Anonymous profiles cannot invoke authenticated ListAllMyBuckets.",
            )
        } else {
            probe_list_buckets(&client).await
        };
        caps.insert(
            CapabilityKey::ListBuckets.as_str().to_string(),
            list_buckets,
        );

        let create_bucket = if profile.stored.anonymous {
            CapabilityDecision::new(
                CapabilityKey::CreateBucket,
                CapabilityStatus::Denied,
                CapabilitySource::DefaultAnonymous,
                "Anonymous profiles cannot create buckets.",
            )
        } else {
            CapabilityDecision::new(
                CapabilityKey::CreateBucket,
                CapabilityStatus::Unknown,
                CapabilitySource::Probe,
                "CreateBucket is not probed non-destructively.",
            )
        };
        caps.insert(
            CapabilityKey::CreateBucket.as_str().to_string(),
            create_bucket,
        );

        let report = ServicePermissionReport {
            profile_id: profile.stored.id.clone(),
            anonymous: profile.stored.anonymous,
            capabilities: caps,
            notes,
            evaluated_at: Utc::now(),
        };

        self.service_cache.insert(cache_key, report.clone()).await;
        Ok(report)
    }

    pub async fn evaluate_bucket_permissions(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        requested_prefix: Option<&str>,
        requested_key: Option<&str>,
        include_write_probe: bool,
        force_refresh: bool,
    ) -> Result<BucketPermissionReport, AppError> {
        let (effective_prefix, effective_key) =
            enforce_root_prefix_scope(&profile.stored, bucket, requested_prefix, requested_key)?;

        let cache_key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.clone(),
        );

        if !force_refresh && !include_write_probe && effective_key.is_none() {
            let mut cached = self
                .bucket_cache
                .try_get_with(cache_key.clone(), async {
                    self.compute_bucket_permissions(
                        profile,
                        bucket,
                        requested_prefix,
                        effective_prefix.clone(),
                        None,
                        false,
                    )
                    .await
                })
                .await
                .map_err(|err| clone_app_error(&err))?;

            self.apply_observed_denials(
                profile,
                bucket,
                &effective_prefix,
                &mut cached.capabilities,
            )
            .await;
            recompute_derived_capabilities(&mut cached.capabilities, profile.stored.anonymous);
            cached.summary_badge = compute_summary_badge(&cached.capabilities);
            return Ok(cached);
        }

        let report = self
            .compute_bucket_permissions(
                profile,
                bucket,
                requested_prefix,
                effective_prefix,
                effective_key.clone(),
                include_write_probe,
            )
            .await?;

        if effective_key.is_none() {
            self.bucket_cache.insert(cache_key, report.clone()).await;
        }
        Ok(report)
    }

    async fn compute_bucket_permissions(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        requested_prefix: Option<&str>,
        effective_prefix: String,
        effective_key: Option<String>,
        include_write_probe: bool,
    ) -> Result<BucketPermissionReport, AppError> {
        let client = self.s3.get_or_build(profile).await?;
        let mut caps = BTreeMap::new();

        for &cap in CapabilityKey::BUCKET_AND_OBJECT {
            caps.insert(
                cap.as_str().to_string(),
                CapabilityDecision::new(
                    cap,
                    CapabilityStatus::Unknown,
                    CapabilitySource::Probe,
                    "Pending evaluation.",
                ),
            );
        }

        // Layer 1: Bucket Policy + Bucket/Object ACLs
        let (policy_fetch, bucket_acl_res, object_acl_res) = tokio::join!(
            fetch_bucket_policy(&client, bucket),
            fetch_bucket_acl(&client, bucket),
            async {
                if let Some(ref k) = effective_key {
                    Some(fetch_object_acl(&client, bucket, k).await)
                } else {
                    None
                }
            }
        );

        let mut policy_evaluated = false;
        match policy_fetch {
            PolicyFetchResult::Present(raw_policy) => {
                caps.insert(
                    CapabilityKey::GetBucketPolicy.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketPolicy,
                        CapabilityStatus::Allowed,
                        CapabilitySource::Policy,
                        "GetBucketPolicy returned readable bucket policy.",
                    ),
                );
                let ctx = PolicyEvalContext {
                    bucket: bucket.to_string(),
                    effective_prefix: effective_prefix.clone(),
                    key: effective_key.clone(),
                    anonymous: profile.stored.anonymous,
                };
                if let Ok(eval) = evaluate_bucket_policy(&raw_policy, &ctx) {
                    policy_evaluated = true;
                    for (cap, verdict) in eval.verdicts {
                        match verdict {
                            PolicyVerdict::ExplicitDeny { sid } => {
                                let sid_msg = sid
                                    .as_deref()
                                    .map(|s| format!(" (Sid: {s})"))
                                    .unwrap_or_default();
                                caps.insert(
                                    cap.as_str().to_string(),
                                    CapabilityDecision::new(
                                        cap,
                                        CapabilityStatus::Denied,
                                        CapabilitySource::Policy,
                                        format!("Explicitly denied by bucket policy{sid_msg}."),
                                    ),
                                );
                            }
                            PolicyVerdict::ExplicitAllow { sid } => {
                                let sid_msg = sid
                                    .as_deref()
                                    .map(|s| format!(" (Sid: {s})"))
                                    .unwrap_or_default();
                                caps.insert(
                                    cap.as_str().to_string(),
                                    CapabilityDecision::new(
                                        cap,
                                        CapabilityStatus::Allowed,
                                        CapabilitySource::Policy,
                                        format!("Explicitly allowed by bucket policy{sid_msg}."),
                                    ),
                                );
                            }
                            PolicyVerdict::NoMatch => {}
                        }
                    }
                }
            }
            PolicyFetchResult::Absent => {
                caps.insert(
                    CapabilityKey::GetBucketPolicy.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketPolicy,
                        CapabilityStatus::Allowed,
                        CapabilitySource::Probe,
                        "GetBucketPolicy permitted (no bucket policy attached).",
                    ),
                );
            }
            PolicyFetchResult::Denied(code) => {
                caps.insert(
                    CapabilityKey::GetBucketPolicy.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketPolicy,
                        CapabilityStatus::Denied,
                        CapabilitySource::Probe,
                        format!("GetBucketPolicy denied ({code})."),
                    ),
                );
            }
            PolicyFetchResult::Unsupported(code) => {
                caps.insert(
                    CapabilityKey::GetBucketPolicy.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketPolicy,
                        CapabilityStatus::Unsupported,
                        CapabilitySource::Probe,
                        format!("GetBucketPolicy unsupported ({code})."),
                    ),
                );
            }
            PolicyFetchResult::Error(msg) => {
                caps.insert(
                    CapabilityKey::GetBucketPolicy.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketPolicy,
                        CapabilityStatus::Unknown,
                        CapabilitySource::Probe,
                        format!("GetBucketPolicy inconclusive: {msg}"),
                    ),
                );
            }
        }

        let mut acl_evaluated = false;
        match bucket_acl_res {
            Ok(acl) => {
                acl_evaluated = true;
                caps.insert(
                    CapabilityKey::GetBucketAcl.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketAcl,
                        CapabilityStatus::Allowed,
                        CapabilitySource::Acl,
                        "GetBucketAcl succeeded.",
                    ),
                );
                for (cap, decision) in
                    evaluate_acl_grants(&acl.grants, false, profile.stored.anonymous)
                {
                    apply_if_not_denied(&mut caps, cap, decision);
                }
            }
            Err(ProbeErrorKind::Denied(code)) => {
                caps.insert(
                    CapabilityKey::GetBucketAcl.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketAcl,
                        CapabilityStatus::Denied,
                        CapabilitySource::Probe,
                        format!("GetBucketAcl denied ({code})."),
                    ),
                );
            }
            Err(ProbeErrorKind::Unsupported(code)) => {
                caps.insert(
                    CapabilityKey::GetBucketAcl.as_str().to_string(),
                    CapabilityDecision::new(
                        CapabilityKey::GetBucketAcl,
                        CapabilityStatus::Unsupported,
                        CapabilitySource::Probe,
                        format!("GetBucketAcl unsupported ({code})."),
                    ),
                );
            }
            Err(_) => {}
        }

        if let Some(obj_acl_res) = object_acl_res {
            match obj_acl_res {
                Ok(acl) => {
                    acl_evaluated = true;
                    caps.insert(
                        CapabilityKey::ReadObjectAcl.as_str().to_string(),
                        CapabilityDecision::new(
                            CapabilityKey::ReadObjectAcl,
                            CapabilityStatus::Allowed,
                            CapabilitySource::Acl,
                            "GetObjectAcl succeeded.",
                        ),
                    );
                    for (cap, decision) in
                        evaluate_acl_grants(&acl.grants, true, profile.stored.anonymous)
                    {
                        apply_if_not_denied(&mut caps, cap, decision);
                    }
                }
                Err(ProbeErrorKind::Denied(code)) => {
                    caps.insert(
                        CapabilityKey::ReadObjectAcl.as_str().to_string(),
                        CapabilityDecision::new(
                            CapabilityKey::ReadObjectAcl,
                            CapabilityStatus::Denied,
                            CapabilitySource::Probe,
                            format!("GetObjectAcl denied ({code})."),
                        ),
                    );
                }
                Err(ProbeErrorKind::Unsupported(code)) => {
                    caps.insert(
                        CapabilityKey::ReadObjectAcl.as_str().to_string(),
                        CapabilityDecision::new(
                            CapabilityKey::ReadObjectAcl,
                            CapabilityStatus::Unsupported,
                            CapabilitySource::Probe,
                            format!("GetObjectAcl unsupported ({code})."),
                        ),
                    );
                }
                Err(_) => {}
            }
        }

        // Layer 2: Safe non-destructive live probes (skipping items already Denied by policy)
        let is_policy_denied = |caps: &BTreeMap<String, CapabilityDecision>, cap: CapabilityKey| {
            caps.get(cap.as_str()).is_some_and(|d| {
                d.status == CapabilityStatus::Denied && d.source == CapabilitySource::Policy
            })
        };

        let (head_res, list_res, loc_res, ver_res, cors_res, mpu_res) = tokio::join!(
            async {
                if is_policy_denied(&caps, CapabilityKey::HeadBucket) {
                    None
                } else {
                    Some(probe_head_bucket(&client, bucket).await)
                }
            },
            async {
                if is_policy_denied(&caps, CapabilityKey::ListObjects) {
                    None
                } else {
                    Some(probe_list_objects_sample(&client, bucket, &effective_prefix).await)
                }
            },
            async {
                if is_policy_denied(&caps, CapabilityKey::GetBucketLocation) {
                    None
                } else {
                    Some(probe_bucket_location(&client, bucket).await)
                }
            },
            async {
                if is_policy_denied(&caps, CapabilityKey::GetBucketVersioning) {
                    None
                } else {
                    Some(probe_bucket_versioning(&client, bucket).await)
                }
            },
            async {
                if is_policy_denied(&caps, CapabilityKey::GetBucketCors) {
                    None
                } else {
                    Some(probe_bucket_cors(&client, bucket).await)
                }
            },
            async {
                if is_policy_denied(&caps, CapabilityKey::ListMultipartUploads) {
                    None
                } else {
                    Some(probe_list_multipart_uploads(&client, bucket).await)
                }
            }
        );

        if let Some(d) = head_res {
            merge_probe_decision(&mut caps, CapabilityKey::HeadBucket, d);
        }
        let sample_key = if let Some((list_decision, sample)) = list_res {
            merge_probe_decision(&mut caps, CapabilityKey::ListObjects, list_decision);
            effective_key.clone().or(sample)
        } else {
            effective_key.clone()
        };
        if let Some(d) = loc_res {
            merge_probe_decision(&mut caps, CapabilityKey::GetBucketLocation, d);
        }
        if let Some(d) = ver_res {
            merge_probe_decision(&mut caps, CapabilityKey::GetBucketVersioning, d);
        }
        if let Some(d) = cors_res {
            merge_probe_decision(&mut caps, CapabilityKey::GetBucketCors, d);
        }
        if let Some(d) = mpu_res {
            merge_probe_decision(&mut caps, CapabilityKey::ListMultipartUploads, d);
        }

        if let Some(ref sample) = sample_key {
            let (read_res, tag_res) = tokio::join!(
                async {
                    if is_policy_denied(&caps, CapabilityKey::ReadObject) {
                        None
                    } else {
                        Some(probe_read_object(&client, bucket, sample).await)
                    }
                },
                async {
                    if is_policy_denied(&caps, CapabilityKey::ReadObjectTags) {
                        None
                    } else {
                        Some(probe_object_tagging(&client, bucket, sample).await)
                    }
                }
            );
            if let Some(d) = read_res {
                merge_probe_decision(&mut caps, CapabilityKey::ReadObject, d);
            }
            if let Some(d) = tag_res {
                merge_probe_decision(&mut caps, CapabilityKey::ReadObjectTags, d);
            }
        }

        // Anonymous profile defaults ungranted mutations to Denied (DefaultAnonymous)
        if profile.stored.anonymous {
            for cap in [
                CapabilityKey::WriteObject,
                CapabilityKey::WriteObjectTags,
                CapabilityKey::DeleteObject,
                CapabilityKey::AbortMultipartUpload,
                CapabilityKey::ListMultipartUploads,
                CapabilityKey::GetBucketVersioning,
                CapabilityKey::GetBucketCors,
            ] {
                if caps
                    .get(cap.as_str())
                    .is_some_and(|d| d.status == CapabilityStatus::Unknown)
                {
                    caps.insert(
                        cap.as_str().to_string(),
                        CapabilityDecision::new(
                            cap,
                            CapabilityStatus::Denied,
                            CapabilitySource::DefaultAnonymous,
                            "Write and administrative mutations are denied by default on anonymous profiles.",
                        ),
                    );
                }
            }
        }

        // Layer 3: Opt-in non-committing write probe
        let mut write_probe_executed = false;
        if include_write_probe
            && !profile.stored.anonymous
            && !is_policy_denied(&caps, CapabilityKey::WriteObject)
        {
            write_probe_executed = true;
            let (write_dec, abort_dec) =
                run_opt_in_write_probe(&client, bucket, &effective_prefix).await;
            caps.insert(CapabilityKey::WriteObject.as_str().to_string(), write_dec);
            caps.insert(
                CapabilityKey::AbortMultipartUpload.as_str().to_string(),
                abort_dec,
            );
        }

        // Apply any cached passive 403 denials and recompute derived caps
        self.apply_observed_denials(profile, bucket, &effective_prefix, &mut caps)
            .await;
        recompute_derived_capabilities(&mut caps, profile.stored.anonymous);
        let summary_badge = compute_summary_badge(&caps);

        let report = BucketPermissionReport {
            profile_id: profile.stored.id.clone(),
            bucket: bucket.to_string(),
            prefix: requested_prefix.unwrap_or("").to_string(),
            effective_prefix,
            key: effective_key,
            summary_badge,
            capabilities: caps,
            policy_evaluated,
            acl_evaluated,
            write_probe_executed,
            evaluated_at: Utc::now(),
        };

        Ok(report)
    }

    /// Enforces root_prefix and capability permission gating prior to executing an S3 operation.
    pub async fn require_capability(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        prefix_or_key: Option<&str>,
        is_key: bool,
        cap: CapabilityKey,
    ) -> Result<(String, Option<String>), AppError> {
        let (effective_prefix, effective_key) = if is_key {
            let key_dir = prefix_or_key.and_then(|k| {
                let trimmed = k.trim_start_matches('/');
                trimmed.rsplit_once('/').map(|(dir, _)| format!("{dir}/"))
            });
            enforce_root_prefix_scope(&profile.stored, bucket, key_dir.as_deref(), prefix_or_key)?
        } else {
            enforce_root_prefix_scope(&profile.stored, bucket, prefix_or_key, None)?
        };

        let resource = match effective_key {
            Some(ref k) => format!("s3://{bucket}/{k}"),
            None => format!("s3://{bucket}/{effective_prefix}"),
        };

        // Fast check against passive observed denials first (both prefix-specific and bucket-root)
        if let Some(denial) = self
            .lookup_observed_denial(profile, bucket, &effective_prefix, cap)
            .await
        {
            return Err(
                AppError::s3_access_denied(cap.as_str(), resource, denial.reason).with_details(
                    json!({
                        "source": denial.source,
                        "s3_actions": denial.s3_actions
                    }),
                ),
            );
        }

        let report = self
            .evaluate_bucket_permissions(
                profile,
                bucket,
                Some(&effective_prefix),
                None,
                false,
                false,
            )
            .await?;

        if let Some(decision) = report.capabilities.get(cap.as_str())
            && decision.status == CapabilityStatus::Denied
        {
            return Err(AppError::s3_access_denied(
                cap.as_str(),
                resource,
                decision.reason.clone(),
            )
            .with_details(json!({
                "source": decision.source,
                "s3_actions": decision.s3_actions
            })));
        }

        Ok((effective_prefix, effective_key))
    }

    /// Records a passive 403 AccessDenied observed during live S3 execution into caches.
    pub async fn record_observed_denial(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        cap: CapabilityKey,
        reason: impl Into<String>,
    ) {
        let decision = CapabilityDecision::new(
            cap,
            CapabilityStatus::Denied,
            CapabilitySource::ObservedError,
            reason,
        );
        let d_key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.to_string(),
            cap,
        );
        self.observed_denials.insert(d_key, decision.clone()).await;

        let b_key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.to_string(),
        );
        if let Some(mut cached) = self.bucket_cache.get(&b_key).await {
            cached
                .capabilities
                .insert(cap.as_str().to_string(), decision);
            recompute_derived_capabilities(&mut cached.capabilities, profile.stored.anonymous);
            cached.summary_badge = compute_summary_badge(&cached.capabilities);
            self.bucket_cache.insert(b_key, cached).await;
        }
    }

    pub async fn inspect_bucket_policy(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
    ) -> Result<BucketPolicyResponse, AppError> {
        let _ = enforce_root_prefix_scope(&profile.stored, bucket, None, None)?;
        let client = self.s3.get_or_build(profile).await?;
        Ok(inspect_bucket_policy_full(&client, bucket).await)
    }

    pub async fn inspect_acl(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        requested_key: Option<&str>,
    ) -> Result<AclResponse, AppError> {
        let (_, effective_key) =
            enforce_root_prefix_scope(&profile.stored, bucket, None, requested_key)?;
        let client = self.s3.get_or_build(profile).await?;

        let res = match effective_key.as_deref() {
            Some(key) => fetch_object_acl(&client, bucket, key).await,
            None => fetch_bucket_acl(&client, bucket).await,
        };

        Ok(match res {
            Ok(acl) => acl,
            Err(ProbeErrorKind::Unsupported(code)) => AclResponse {
                bucket: bucket.to_string(),
                key: effective_key,
                supported: false,
                owner_id: None,
                owner_display_name: None,
                grants: Vec::new(),
                note: Some(format!(
                    "ACLs are unsupported or disabled by provider ({code})."
                )),
            },
            Err(ProbeErrorKind::Denied(code)) => {
                return Err(AppError::s3_access_denied(
                    if effective_key.is_some() {
                        "read_object_acl"
                    } else {
                        "get_bucket_acl"
                    },
                    format!("s3://{bucket}"),
                    format!("S3 denied ACL read ({code})."),
                ));
            }
            Err(ProbeErrorKind::NotFound(code)) => AclResponse {
                bucket: bucket.to_string(),
                key: effective_key,
                supported: false,
                owner_id: None,
                owner_display_name: None,
                grants: Vec::new(),
                note: Some(format!("ACL target not found ({code}).")),
            },
            Err(ProbeErrorKind::Transient(msg)) => {
                return Err(AppError::s3_unreachable(format!(
                    "ACL lookup failed: {msg}"
                )));
            }
        })
    }

    async fn lookup_observed_denial(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        cap: CapabilityKey,
    ) -> Option<CapabilityDecision> {
        let specific = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.to_string(),
            cap,
        );
        if let Some(d) = self.observed_denials.get(&specific).await {
            return Some(d);
        }
        if !effective_prefix.is_empty() {
            let root = (
                profile.stored.id.clone(),
                profile.revision,
                bucket.to_string(),
                String::new(),
                cap,
            );
            if let Some(d) = self.observed_denials.get(&root).await {
                return Some(d);
            }
        }
        None
    }

    async fn apply_observed_denials(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        caps: &mut BTreeMap<String, CapabilityDecision>,
    ) {
        for &cap in CapabilityKey::BUCKET_AND_OBJECT {
            if let Some(denial) = self
                .lookup_observed_denial(profile, bucket, effective_prefix, cap)
                .await
            {
                caps.insert(cap.as_str().to_string(), denial);
            }
        }
    }
}

fn apply_if_not_denied(
    caps: &mut BTreeMap<String, CapabilityDecision>,
    cap: CapabilityKey,
    decision: CapabilityDecision,
) {
    let existing_denied = caps
        .get(cap.as_str())
        .is_some_and(|d| d.status == CapabilityStatus::Denied);
    if !existing_denied {
        caps.insert(cap.as_str().to_string(), decision);
    }
}

fn merge_probe_decision(
    caps: &mut BTreeMap<String, CapabilityDecision>,
    cap: CapabilityKey,
    probe: CapabilityDecision,
) {
    let existing = caps.get(cap.as_str());
    if let Some(prev) = existing
        && prev.status == CapabilityStatus::Denied
        && prev.source == CapabilitySource::Policy
    {
        return;
    }
    // If probe returned Unknown/inconclusive while Policy/ACL already proved Allowed, keep Allowed.
    if probe.status == CapabilityStatus::Unknown
        && let Some(prev) = existing
        && prev.status == CapabilityStatus::Allowed
    {
        return;
    }
    caps.insert(cap.as_str().to_string(), probe);
}

fn clone_app_error(err: &AppError) -> AppError {
    let mut out = AppError::new(err.status, err.code, err.message.clone());
    if let Some(ref action) = err.action {
        out = out.with_action(action.clone());
    }
    if let Some(ref resource) = err.resource {
        out = out.with_resource(resource.clone());
    }
    if let Some(ref details) = err.details {
        out = out.with_details(details.clone());
    }
    out
}
