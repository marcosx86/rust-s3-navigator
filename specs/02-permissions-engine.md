# `specs/02-permissions-engine.md` — Multi-Layer S3 Permission Evaluation & Gating

## 1. Purpose & Owned Files

Evaluates the complete spectrum of S3 permissions across AWS S3 and S3-compatible providers (MinIO, Cloudflare R2, Ceph RGW, Garage, Backblaze B2, Wasabi), surfaces exact reasons and provenance to the UI, caches results with bounded TTL, and enforces permission gating across every backend endpoint (Decision 5.3).

### Owned Files
- `src/permissions/mod.rs`
- `src/permissions/types.rs`
- `src/permissions/policy_eval.rs`
- `src/permissions/acl_eval.rs`
- `src/permissions/probes.rs`
- `src/permissions/engine.rs`
- `tests/test_permissions_engine.rs`

---

## 2. Capability Taxonomy

Every permission check resolves to a capability entry:

```rust
pub struct CapabilityDecision {
    pub status: CapabilityStatus,      // allowed | denied | unknown | unsupported
    pub source: CapabilitySource,      // policy | acl | probe | write_probe | derived | observed_error | default_anonymous
    pub reason: String,                // Human-readable explanation for UI tooltip & logs
    pub s3_actions: Vec<String>,       // e.g. ["s3:GetObject"]
    pub checked_at: DateTime<Utc>,
}
```

### Complete Capability Matrix

| Scope | Capability Name | Underlying S3 Actions / Logic |
| :--- | :--- | :--- |
| Service | `list_buckets` | `s3:ListAllMyBuckets` (`ListBuckets`) |
| Service | `create_bucket` | `s3:CreateBucket` (evaluated from policy if accessible, else `unknown`) |
| Bucket | `head_bucket` | `s3:ListBucket` (`HeadBucket`) |
| Bucket | `list_objects` | `s3:ListBucket` (`ListObjectsV2(max_keys=1)`) |
| Bucket | `get_bucket_location` | `s3:GetBucketLocation` |
| Bucket | `get_bucket_versioning` | `s3:GetBucketVersioning` |
| Bucket | `get_bucket_policy` | `s3:GetBucketPolicy` |
| Bucket | `get_bucket_acl` | `s3:GetBucketAcl` |
| Bucket | `get_bucket_cors` | `s3:GetBucketCors` |
| Bucket | `list_multipart_uploads` | `s3:ListBucketMultipartUploads` |
| Prefix/Object | `read_object` | `s3:GetObject` |
| Prefix/Object | `read_object_tags` | `s3:GetObjectTagging` |
| Prefix/Object | `read_object_acl` | `s3:GetObjectAcl` |
| Prefix/Object | `presign_get` | `allowed` iff `!profile.anonymous && read_object != denied` |
| Prefix/Object | `write_object` | `s3:PutObject` |
| Prefix/Object | `write_object_tags` | `s3:PutObjectTagging` |
| Prefix/Object | `delete_object` | `s3:DeleteObject` |
| Prefix/Object | `abort_multipart_upload` | `s3:AbortMultipartUpload` |
| Prefix/Object (Derived) | `copy_object` | `allowed` iff `read_object == allowed && write_object == allowed`; `denied` if either `denied`; else `unknown` |
| Prefix/Object (Derived) | `rename_or_move` | `allowed` iff `read_object == allowed && write_object == allowed && delete_object == allowed`; `denied` if any `denied`; else `unknown` |
| Prefix/Object (Derived) | `presign_put` | `allowed` iff `!profile.anonymous && write_object != denied` |

---

## 3. Three-Layer Evaluation Pipeline

For a given `(profile_id, bucket, prefix, optional key)`:

### Layer 1 — Static Policy & ACL Inspection (Best-Effort)
1. **Bucket Policy (`GetBucketPolicy` + `GetBucketPolicyStatus` + `GetPublicAccessBlock`):**
   - Calls `GetBucketPolicy`. If `200`, parses IAM policy JSON (`Version`, `Statement[]`).
   - Evaluates statements against the requested `bucket` + normalized `prefix`/`key` ARN (`arn:aws:s3:::<bucket>` / `arn:aws:s3:::<bucket>/<prefix>*`):
     - Supports `Action` & `NotAction` (case-insensitive `s3:*` wildcard globbing).
     - Supports `Resource` & `NotResource` (ARN globbing matching bucket vs object ARN).
     - Evaluates common `Condition` operators (`StringEquals`, `StringLike`, `StringNotEquals`, `StringNotLike`) on `s3:prefix` and `s3:delimiter`.
     - If `profile.anonymous == true`, evaluates strictly statements matching `Principal: "*"` or `{"AWS": "*"}`.
     - Applies **AWS Precedence:** `Explicit Deny > Explicit Allow > No Statement Match (leaves decision open to IAM user policy / Layer 2 probes)`.
     - *Important IAM nuance:* Because S3 callers often have IAM identity policies not visible via `GetBucketPolicy`, **absence of a bucket policy allow does NOT mark an authenticated user `denied`** — only an **explicit `Deny`** in bucket policy marks `denied` statically (except for `anonymous == true`, where absence of public allow implies `denied` unless ACL grants `AllUsers` READ).
2. **ACL Evaluation (`GetBucketAcl` / `GetObjectAcl`):**
   - If readable, inspects `Grants` (`READ`, `WRITE`, `READ_ACP`, `WRITE_ACP`, `FULL_CONTROL`) for the authenticated owner or `AllUsers`/`AuthenticatedUsers` URI.
   - Ignores gracefully (`unsupported`) on providers that disable ACLs (AWS BucketOwnerEnforced, R2, Garage).

### Layer 2 — Safe Non-Destructive Live Probes
Executes lightweight read-only probes (skipping capabilities already decisively `denied` by an explicit policy `Deny`):
1. `HeadBucket(bucket)`
2. `ListObjectsV2(bucket, prefix, delimiter="/", max_keys=1)` -> confirms `list_objects`, and if a sample object key is returned (or `key` param provided), enables safe read probes:
3. `HeadObject(bucket, sample_key)` + `GetObject(bucket, sample_key, Range: "bytes=0-0")` -> distinguishes `ListBucket`-only access from actual `GetObject` read permission!
4. `GetBucketVersioning`, `GetBucketCors`, `ListMultipartUploads(max_uploads=1)` (and `GetObjectTagging` when `sample_key` exists).
5. HTTP error classification:
   - `200`/`206` -> `allowed` (`probe`)
   - `403 AccessDenied` -> `denied` (`probe`)
   - `404 NoSuchKey` / `NoSuchBucketPolicy` / `NoSuchCORSConfiguration` -> does **not** imply denied (`NoSuchBucketPolicy` means no resource policy; `404` on empty bucket doesn't deny)
   - `405 MethodNotAllowed` / `501 NotImplemented` -> `unsupported` (`probe`)

### Layer 3 — Opt-In Write Probe & Passive `403` Learning
1. **Opt-In Safe Write Probe (`POST .../permissions/probe` with `include_write_probe: true`):**
   - Disabled by default on routine navigation so browsing NEVER creates or aborts operations silently.
   - When explicitly invoked by the user (e.g., clicking "Test Write Permissions" in the Permissions Inspector), performs `CreateMultipartUpload` on key `<effective_prefix>.s3nav-perm-probe-<uuid>` followed **immediately** in a `finally`-style drop/cleanup guard by `AbortMultipartUpload(upload_id)` — **zero objects are ever committed**!
   - Results:
     - Both succeed -> `write_object: allowed` (`write_probe`), `abort_multipart_upload: allowed` (`write_probe`).
     - `CreateMultipartUpload` returns `403` -> `write_object: denied`.
     - `CreateMultipartUpload` returns `501`/`405` (e.g., simple S3 gateway without multipart) -> `write_object: unknown`.
2. **Passive Error Learning:**
   - Whenever ANY operational handler (upload, copy, move, delete, tag update, download, thumbnail fetch) encounters `403 AccessDenied` from S3, it immediately records `CapabilityDecision { status: Denied, source: ObservedError, ... }` into the permission cache for `(profile_id, bucket, prefix_scope)` so subsequent UI refreshes and requests immediately reflect reality without extra probes.

---

## 4. Caching & Enforcement Contract

- **Cache Key:** `(profile_id, profile_revision, bucket, normalized_prefix)` stored in `moka::future::Cache` with TTL `permissions_ttl_secs` (default `300s`).
- **Mutation Invalidation:** Any explicit `POST .../probe` with `force_refresh: true` or profile update invalidates matching cache entries.
- **Strict Enforcement Middleware / Helper:**
  - `require_capability(profile, bucket, key_or_prefix, Capability::...)`:
    - Checks cached decision; if no cached decision exists yet, triggers Layer 1+2 evaluation (for bucket/prefix operations).
    - If `status == Denied`: **immediately returns `403 S3_ACCESS_DENIED`** with `{ action, resource, details: { reason, source } }` without issuing forbidden mutation calls.
    - If `status == Allowed` or `status == Unknown` (e.g., write capabilities before opt-in write probe has been run): allows the operation to proceed to S3 and passively learns from S3's authoritative response (`200` -> can optionally refine, `403` -> immediately caches `Denied` and returns `403 S3_ACCESS_DENIED`).

---

## 5. HTTP API Contract

| Method & Path | Query / Body | Response |
| :--- | :--- | :--- |
| `GET /api/v1/profiles/{profile_id}/permissions` | `refresh?: bool` | Service-level capability summary (`list_buckets`, `create_bucket`, profile notes) |
| `GET /api/v1/profiles/{profile_id}/buckets/{bucket}/permissions` | `prefix?: String`, `key?: String`, `refresh?: bool` | Full `BucketPermissionReport` (service + bucket + prefix/object capabilities, `summary_badge`: `"read-write" \| "read-only" \| "write-only" \| "list-only" \| "restricted"`) |
| `POST /api/v1/profiles/{profile_id}/buckets/{bucket}/permissions/probe` | `{ prefix?, key?, include_write_probe: bool, force_refresh: bool }` | Re-evaluates layers 1–3 and returns updated `BucketPermissionReport` |
| `GET /api/v1/profiles/{profile_id}/buckets/{bucket}/policy` | — | `{ has_policy: bool, raw_json?: Value, is_public?: bool, error_if_denied?: String }` (read-only viewer) |
| `GET /api/v1/profiles/{profile_id}/buckets/{bucket}/acl` | `key?: String` | Parsed owner + grants list (`grantee`, `permission`) or `unsupported`/`denied` note |

---

## 6. Use-Case Test Plan

1. **`test_iam_policy_explicit_deny_overrides_allow`:** Evaluates IAM policy containing `"Effect": "Allow"` on `arn:aws:s3:::photos/*` paired with `"Effect": "Deny"` on `arn:aws:s3:::photos/private/*`, asserting `private/` resolves to `Denied` (`source: policy`) while `public/` resolves to `Allowed`.
2. **`test_iam_prefix_condition_and_not_action`:** Verifies `Condition: { "StringLike": { "s3:prefix": ["albums/*"] } }` and `NotAction: ["s3:DeleteObject"]` behave accurately.
3. **`test_anonymous_acl_and_policy_evaluation`:** Anonymous profile evaluates `AllUsers` READ ACL or `Principal: "*"` policy cleanly, defaulting write/delete to `Denied`.
4. **`test_probe_distinguishes_list_only_vs_read_only_vs_read_write`:** Mock/MinIO integration test verifies `ListObjectsV2=200` + `GetObject=403` yields `list_objects=allowed, read_object=denied`, and opt-in write probe (`CreateMultipartUpload` + `AbortMultipartUpload`) accurately determines `write_object` while leaving zero objects and zero active multipart uploads.
5. **`test_passive_403_learning_updates_cache`:** Operation initially allowed (`write_object: unknown`) hits S3 `403 AccessDenied`, returning `403 S3_ACCESS_DENIED` and flipping subsequent `GET .../permissions` to `write_object: denied` (`source: observed_error`).
6. **`test_root_prefix_enforced_before_permission_eval`:** Accessing outside `profile.root_prefix` is immediately rejected with `403 S3_ACCESS_DENIED` (`outside root_prefix`).
