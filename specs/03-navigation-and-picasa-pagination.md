# `specs/03-navigation-and-picasa-pagination.md` — Bucket/Prefix Navigation, Picasa Pagination & Object Operations

## 1. Purpose & Owned Files

Implements bucket/prefix navigation with single-bucket fallback, hybrid Google Picasa-style numbered pagination, sorting/filtering, and full permission-gated object operations (upload, multipart upload, copy, move/rename, delete/batch-delete, folder creation, tags, presigned URLs).

### Owned Files
- `src/navigation/mod.rs`
- `src/navigation/types.rs`
- `src/navigation/indexer.rs`
- `src/navigation/objects.rs`
- `src/navigation/routes.rs`
- `tests/test_navigation_and_picasa.rs`

---

## 2. Bucket Listing & Single-Bucket Fallback

`GET /api/v1/profiles/{profile_id}/buckets`:
1. Checks `list_buckets` permission / executes `ListBuckets`.
2. If `ListBuckets` succeeds: returns all buckets (`name`, `creation_date`), plus `source: "list_buckets"`.
3. If `ListBuckets` fails with `403 AccessDenied` AND `profile.default_bucket` is configured:
   - Probes `HeadBucket(default_bucket)` or `ListObjectsV2(default_bucket, root_prefix, max_keys=1)`.
   - Returns synthetic single-item bucket list `[ { name: default_bucket, access: "direct_configured" } ]` with `list_buckets_denied: true` so scoped IAM users who lack `s3:ListAllMyBuckets` can still navigate seamlessly!
4. If `ListBuckets` fails with `403` and no `default_bucket` is configured: returns `200` with `buckets: []`, `list_buckets_denied: true`, allowing the UI to render a manual bucket name input field.

---

## 3. Hybrid Google Picasa-Style Numbered Pagination

S3 `ListObjectsV2` only offers opaque forward `ContinuationToken` cursors. Classic Google Picasa requires numbered pages (`« Prev | 1 2 3 ... N | Next »`), item ranges (`49–96 of 1,420`), arbitrary page jumps, and stable sort/filter across folders and objects.

### 3.1 Query Contract (`GET /api/v1/profiles/{profile_id}/buckets/{bucket}/objects`)

| Query Param | Type | Default | Constraints / Semantics |
| :--- | :--- | :--- | :--- |
| `prefix` | `String` | `""` | Normalized folder prefix; combined safely with `profile.root_prefix` |
| `page` | `u32` | `1` | 1-indexed page number (`>= 1`; out-of-range clamped or returns empty `items` with `total_pages`) |
| `per_page` | `u32` | `48` | `1..=500` (UI presets: `24`, `48`, `96`, `192`) |
| `sort` | `SortField` | `name` | `name \| size \| last_modified \| type` |
| `order` | `SortOrder` | `asc` | `asc \| desc` |
| `search` | `Option<String>` | `None` | Case-insensitive substring filter on item display name |
| `media_type` | `MediaFilter` | `all` | `all \| image \| video \| audio \| other` (folders always preserved unless `search` filters them out, or `include_folders` flag defaults `true`) |
| `include_folders` | `bool` | `true` | Whether `CommonPrefixes` folders appear on page 1..N |
| `refresh` | `bool` | `false` | Forces re-fetch bypassing prefix index cache |

### 3.2 Two-Mode Execution Engine

1. **Mode A — Indexed Prefix Mode (`<= index_max_entries`, default `50,000`):**
   - Collects all `CommonPrefixes` (folders) and `Contents` (excluding the zero-byte self-folder marker `<prefix>` itself) at `delimiter = "/"` up to `index_max_entries`.
   - Stores a compact `PrefixSnapshot` in `moka` cache keyed by `(profile_id, profile_revision, bucket, effective_prefix)` with TTL `index_ttl_secs` (`60s`).
   - Performs instant in-memory filtering (`search`, `media_type`) and deterministic sorting (**folders always grouped first**, sorted cleanly among themselves, followed by objects sorted by `sort`/`order` with tie-breaker `key asc`).
   - Computes exact `total_items`, `total_folders`, `total_objects`, `total_pages = ceil(total_items / per_page)`, and builds a Picasa pagination window (`pagination.pages`: `[1, null, 4, 5, 6, null, 24]` where `null` represents ellipsis).
   - Response includes `mode: "indexed"`, `truncated: false`.

2. **Mode B — Bookmarked Cursor Fallback (`> index_max_entries`):**
   - If `ListObjectsV2` exceeds `index_max_entries` items in one prefix, stops eagerly buffering into RAM and transitions that prefix entry to **Bookmarked Mode**.
   - Stores S3 `ContinuationToken` bookmarks per page (`page -> start_token`) up to the explored frontier + 1-page lookahead.
   - Returns `mode: "bookmarked"`, `truncated: true`, `has_next`, `known_total_pages`, and applies filter/sort cleanly per S3 page while warning the UI (`"Large prefix (>50,000 items): using streaming page bookmarks"`).

### 3.3 Response Payload & Single-Trip Permissions

Every `GET .../objects` response returns:
- `bucket`, `prefix`, `effective_prefix` (respecting `root_prefix`)
- `breadcrumbs`: array of `{ label, prefix }`
- `items`: array of `NavItem`:
  - `kind`: `"folder" | "object"`
  - `key`: relative or full S3 key (display `name` extracted cleanly)
  - `name`: basename
  - `size`: `u64` (0 for folders)
  - `last_modified`: `Option<DateTime<Utc>>`
  - `etag`: `Option<String>` (quotes stripped consistently or normalized)
  - `storage_class`: `Option<String>`
  - `content_type`: `Option<String>`
  - `media_kind`: `"folder" | "image" | "video" | "audio" | "other"`
- `pagination`: `{ page, per_page, total_items, total_pages, has_prev, has_next, mode, truncated, page_tokens }`
- `effective_permissions`: `BucketPermissionReport` (cached Layer 1+2 decision for active prefix so the UI immediately gates buttons!)

---

## 4. Permission-Gated Full Object Operations (Decision 5.3)

All object endpoints pass `key` as a **query parameter (`?key=...`)** or **JSON body field**, validate against `profile.root_prefix` (rejecting traversal/escape), enforce the Permission Engine, invalidate affected prefix/thumbnail caches upon mutation, and return structured `ErrorEnvelope` responses.

| Operation | Method & Route | Permission Required | Behavior Details |
| :--- | :--- | :--- | :--- |
| Create Folder | `POST .../folders` | `write_object` | Body `{ prefix, name }`. Validates `name` contains no `/` or `..`; puts 0-byte `<effective_prefix><name>/`. |
| Object Metadata | `GET .../object/metadata?key=...` | `read_object` (or `list_objects` fallback via `HeadObject`) | Calls `HeadObject`; returns size, ETag, `content_type`, `storage_class`, `version_id`, `cache_control`, `user_metadata` (`x-amz-meta-*`). |
| Download Object | `GET .../object/download?key=...` | `read_object` | Streams body with `Content-Disposition: attachment; filename="..."` (RFC 5987 UTF-8 safe), supports `Range` -> `206` / `416`. |
| Single Upload | `PUT .../object?key=...` | `write_object` | Streams HTTP request body directly to S3 `PutObject` (`Content-Type`, optional `X-S3Nav-Meta-*` -> `x-amz-meta-*`). No buffering full file in RAM unless `Content-Length` is missing and chunked fallback needed. |
| Multipart Initiate | `POST .../multipart/initiate?key=...` | `write_object` | Calls `CreateMultipartUpload`, returns `{ upload_id, key, min_part_size_bytes: 5242880 }`. |
| Multipart Upload Part | `PUT .../multipart/{upload_id}/parts/{part_number}?key=...` | `write_object` | Streams chunk to `UploadPart`, returns `{ part_number, etag }`. |
| Multipart Complete | `POST .../multipart/{upload_id}/complete?key=...` | `write_object` | Body `{ parts: [{ part_number, etag }] }`; calls `CompleteMultipartUpload`, invalidates prefix cache. |
| Multipart Abort | `DELETE .../multipart/{upload_id}?key=...` | `abort_multipart_upload` | Calls `AbortMultipartUpload`. |
| Copy Object | `POST .../objects/copy` | `read_object` (src) + `write_object` (dst) | Body `{ source_bucket?, source_key, destination_key, overwrite?: bool }`. Rejects if `destination_key` exists and `!overwrite` (`409 S3_CONFLICT`). |
| Move / Rename | `POST .../objects/move` | `rename_or_move` | Copies `source -> destination`, verifies `HeadObject(destination)`, then `DeleteObject(source)`; invalidates both prefixes + thumbnails. |
| Delete Object | `DELETE .../object?key=...` | `delete_object` | Deletes single object and invalidates prefix + media caches. |
| Batch / Prefix Delete | `POST .../objects/delete-batch` | `delete_object` | Body `{ keys: Vec<String>, recursive_prefix?: String, confirm_prefix?: String }`. If `recursive_prefix` set, requires exact `confirm_prefix == recursive_prefix` safeguard, paginates keys, chunks `DeleteObjects` by 1,000 keys/request, returns `{ deleted, errors }`. |
| Get Object Tags | `GET .../object/tags?key=...` | `read_object_tags` | Calls `GetObjectTagging` -> `{ tags: [{ key, value }] }`. |
| Put Object Tags | `PUT .../object/tags?key=...` | `write_object_tags` | Calls `PutObjectTagging` (max 10 tags, validates key/value lengths). |
| Presigned URL | `POST .../object/presign` | `presign_get` or `presign_put` | Body `{ key, method: "GET" \| "PUT", expires_in_secs? }`. Clamped to `profile.presign_ttl_secs`; returns `403` on anonymous profiles. |

---

## 5. Use-Case Test Plan

1. **`test_single_bucket_fallback_without_list_buckets`:** Profile with `ListBuckets` returning `403` and `default_bucket: "photos"` cleanly resolves `[photos]` and navigates inside it.
2. **`test_picasa_pagination_sorting_filtering`:** Populates bucket/mock with 120 items (folders + images + videos + docs), verifies folders-first ordering, `page=2&per_page=24` exact slice, `sort=size&order=desc`, `media_type=video`, `search=holiday`, and ellipsis window generation.
3. **`test_hybrid_bookmark_fallback_above_threshold`:** Configures `index_max_entries=10` on a 35-item prefix; verifies response transitions cleanly to `mode: "bookmarked"`, `truncated: true`, and navigates page 1 -> 2 -> 3 without loading all items into memory.
4. **`test_special_character_keys_preserved`:** Uploads, reads metadata, thumbnails, and deletes keys containing `folder//double-slash`, spaces, `#fragment`, `%20literal`, and Unicode (`café-日本語.jpg`).
5. **`test_multipart_copy_move_delete_tags_presign_gated`:** End-to-end tests against MinIO verifying multipart upload -> tag write/read -> copy -> move/rename -> presigned GET fetch -> batch delete, plus verifying `403 S3_ACCESS_DENIED` blocks unauthorized writes on a read-only IAM user.
