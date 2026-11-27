# `specs/01-s3-connections-and-config.md` — Configuration Precedence, Persistence & S3 Connections

## 1. Purpose & Owned Files

Defines the strict 5-tier configuration precedence pipeline (Decision 5.5), fail-fast validation semantics, atomic single-tenant `config.toml` persistence, full S3-compatible connection parameters, SSRF/secret protection, observability (`/healthz`, `/readyz`, structured logging), and standard JSON error envelopes.

### Owned Files
- `.env.example`, `config.example.toml`
- `src/main.rs`, `src/lib.rs`, `src/error.rs`, `src/telemetry.rs`
- `src/config/mod.rs`, `src/config/cli.rs`, `src/config/model.rs`, `src/config/loader.rs`, `src/config/store.rs`
- `src/s3/mod.rs`, `src/s3/client.rs`, `src/s3/types.rs`
- `src/api/mod.rs`, `src/api/openapi.rs`
- `tests/test_config_and_profiles.rs`

---

## 2. Five-Tier Configuration Precedence ("Default or Fail")

Every startup configuration field and active/default profile override resolves strictly from highest to lowest precedence:

1. **Tier 1 — CLI Arguments (`clap`):** Explicit command-line flags (`--listen-addr`, `--endpoint-url`, etc.).
2. **Tier 2 — Process Environment Variables:** Explicit `S3NAV_*` variables present in the OS environment when the binary starts; for S3 connection fields where `S3NAV_*` is unset, falls back to standard `AWS_*` variables (`AWS_ENDPOINT_URL`, `AWS_REGION`, `AWS_DEFAULT_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_CA_BUNDLE`).
3. **Tier 3 — `.env` File (`dotenvy`):** Loaded once at startup (without overwriting Tier 2 process environment variables). Path defaults to `.env` in CWD, or `--dotenv-path <PATH>` / `S3NAV_DOTENV_PATH` if set; missing `.env` is ignored unless `--dotenv-path` was explicitly provided and does not exist (fail-fast).
4. **Tier 4 — TOML Config File (`config.toml`):** Config file path itself resolves using Tier 1–3 (`--config` > `S3NAV_CONFIG_PATH` > `./config.toml`; Docker image defaults `S3NAV_CONFIG_PATH=/config/config.toml`).
   - If the resolved config file **exists**, it MUST parse cleanly as valid TOML matching the schema; malformed TOML or wrong field types **MUST fail startup immediately** (never silently fall back or overwrite).
   - If the resolved config file **does not exist**, the app starts with an empty profile store (or env/CLI standalone profile if provided) and lazily creates `config.toml` with `0600` permissions on the first UI profile save, PROVIDED the parent directory is writable or creatable (otherwise fail-fast on save).
5. **Tier 5 — Built-in Defaults OR Fail-Fast:** Fields with documented safe defaults resolve to those defaults; required invariants (e.g., partial credentials, missing CA file, conflicting `anonymous=true` with explicit credentials) fail immediately with an actionable error message and exit code `2`.

---

## 3. Complete Global Configuration Matrix

| Setting | CLI Flag | Env Var | TOML Path | Type & Default | Fail-Fast Rule |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Config File Path | `--config` | `S3NAV_CONFIG_PATH` | *(N/A)* | `PathBuf` (`./config.toml`) | Fail if `--config` explicitly passed on CLI/env? Wait: missing default file is ok; malformed TOML always fails; if `--config` points to a directory, fail |
| Listen Address | `--listen-addr` | `S3NAV_LISTEN_ADDR` | `[server].listen_addr` | `SocketAddr` (`0.0.0.0:8080`) | Fail on invalid `ip:port` |
| Log Level | `--log-level` | `S3NAV_LOG_LEVEL` | `[server].log_level` | `String` (`info`) | Fail on invalid `EnvFilter` directive |
| Log Format | `--log-format` | `S3NAV_LOG_FORMAT` | `[server].log_format` | `pretty \| json` (`pretty`) | Fail on unknown enum |
| CORS Origins | `--cors-allowed-origins` | `S3NAV_CORS_ALLOWED_ORIGINS` | `[server].cors_allowed_origins` | `Vec<String>` (`["http://localhost:5173","http://127.0.0.1:5173"]`) | Fail on malformed origin URL (`*` rejected unless explicit `"*"` in dev) |
| Cache Directory | `--cache-dir` | `S3NAV_CACHE_DIR` | `[cache].dir` | `PathBuf` (`./.cache/s3nav`) | Create if missing; fail if path is not writable directory |
| Index Max Entries | `--index-max-entries` | `S3NAV_INDEX_MAX_ENTRIES` | `[cache].index_max_entries` | `usize` (`50000`) | Must be `>= 100` |
| Index TTL (s) | `--index-ttl-secs` | `S3NAV_INDEX_TTL_SECS` | `[cache].index_ttl_secs` | `u64` (`60`) | Must be `>= 1` |
| Thumbnail Cache (MiB) | `--thumbnail-cache-max-mb` | `S3NAV_THUMBNAIL_CACHE_MAX_MB` | `[cache].thumbnail_cache_max_mb` | `u64` (`512`) | Must be `>= 16` |
| Remux Cache (MiB) | `--remux-cache-max-mb` | `S3NAV_REMUX_CACHE_MAX_MB` | `[cache].remux_cache_max_mb` | `u64` (`2048`) | Must be `>= 64` |
| Remux Session TTL (s) | `--remux-session-ttl-secs` | `S3NAV_REMUX_SESSION_TTL_SECS` | `[cache].remux_session_ttl_secs` | `u64` (`600`) | Must be `>= 30` |
| Stream Chunk Bytes | `--stream-chunk-bytes` | `S3NAV_STREAM_CHUNK_BYTES` | `[cache].stream_chunk_bytes` | `usize` (`2097152` = 2 MiB) | `65536..=16777216` |
| Stream Prefetch Chunks | `--stream-prefetch-chunks` | `S3NAV_STREAM_PREFETCH_CHUNKS` | `[cache].stream_prefetch_chunks` | `usize` (`3`) | `0..=16` |
| Stream Cache RAM (MiB) | `--stream-cache-max-mb` | `S3NAV_STREAM_CACHE_MAX_MB` | `[cache].stream_cache_max_mb` | `u64` (`128`) | Must be `>= 16` |
| Max Image Thumb Input | `--max-image-thumb-bytes` | `S3NAV_MAX_IMAGE_THUMB_BYTES` | `[media].max_image_thumb_bytes` | `u64` (`67108864` = 64 MiB) | `>= 1048576` |
| FFmpeg Max Jobs | `--ffmpeg-max-concurrency` | `S3NAV_FFMPEG_MAX_CONCURRENCY` | `[media].ffmpeg_max_concurrency` | `usize` (`2`) | `1..=16` |
| FFmpeg Binary | `--ffmpeg-path` | `S3NAV_FFMPEG_PATH` | `[media].ffmpeg_path` | `String` (`ffmpeg`) | Checked in `/readyz` (warn at startup, degrade `/readyz` if missing) |
| FFprobe Binary | `--ffprobe-path` | `S3NAV_FFPROBE_PATH` | `[media].ffprobe_path` | `String` (`ffprobe`) | Checked in `/readyz` |
| Enable Video Transcode | `--transcode-enabled` | `S3NAV_TRANSCODE_ENABLED` | `[media].transcode_enabled` | `bool` (`false`) | Boolean |
| Permissions TTL (s) | `--permissions-ttl-secs` | `S3NAV_PERMISSIONS_TTL_SECS` | `[security].permissions_ttl_secs` | `u64` (`300`) | `>= 5` |
| Allow Private Endpoints | `--allow-private-endpoints` | `S3NAV_ALLOW_PRIVATE_ENDPOINTS` | `[security].allow_private_endpoints` | `bool` (`true`) | When `false`, blocks RFC1918/loopback/link-local/metadata IPs (`169.254.169.254`) |
| Allow Metadata IP | `--allow-metadata-ip` | `S3NAV_ALLOW_METADATA_IP` | `[security].allow_metadata_ip` | `bool` (`false`) | Defaults `false` even when `allow_private_endpoints=true` to block AWS IMDS SSRF (`169.254.169.254`, `fd00:ec2::254`) |

---

## 4. Full S3-Compatible Profile Schema & Precedence Overrides

### 4.1 Profile Fields (`[[profiles]]` in `config.toml`)

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `id` | `String` (slug/UUID) | Derived slug or UUID | Immutable unique identifier used in API paths |
| `name` | `String` | Required | Human-readable label shown in UI |
| `endpoint_url` | `Option<String>` | `None` (standard AWS S3) | Custom S3 endpoint (`http://localhost:9000`, `https://<acct>.r2.cloudflarestorage.com`, etc.) |
| `region` | `String` | `"us-east-1"` (when `endpoint_url` set) or required | AWS region or dummy region for S3-compatible providers |
| `anonymous` | `bool` | `false` | Unsigned requests for public buckets; mutually exclusive with credentials |
| `access_key_id` | `Option<String>` | `None` | Static/STS access key ID (must pair with `secret_access_key` unless `anonymous=true`) |
| `secret_access_key` | `Option<SecretString>` | `None` | **Never serialized in API GET/POST responses or logs** |
| `session_token` | `Option<SecretString>` | `None` | Optional temporary STS session token (**never serialized back**) |
| `force_path_style` | `bool` | `false` | `true` forces `endpoint/bucket/key`; `false` uses `bucket.endpoint/key` |
| `request_checksum_calculation` | `when_required \| when_supported` | `when_required` | Controls `aws-sdk-s3` automatic CRC32/CRC64NVME request checksums (`when_required` maximizes MinIO/R2/Ceph compatibility) |
| `response_checksum_validation` | `when_required \| when_supported` | `when_required` | Controls SDK automatic response checksum validation |
| `ca_bundle_path` | `Option<PathBuf>` | `None` | Optional custom PEM CA bundle for internal enterprise S3 endpoints |
| `allow_insecure_tls` | `bool` | `false` | Opt-in skip TLS certificate verification for self-signed homelab MinIO |
| `root_prefix` | `Option<String>` | `None` | Optional prefix jail prepended/enforced on all bucket navigation & key operations |
| `default_bucket` | `Option<String>` | `None` | Fallback bucket shown when user lacks `s3:ListAllMyBuckets` permission |
| `connect_timeout_secs` | `u64` | `5` | TCP/TLS connect timeout (`1..=120`) |
| `read_timeout_secs` | `u64` | `30` | Socket/operation read timeout (`1..=600`) |
| `max_retries` | `u32` | `3` | SDK adaptive/standard retry attempts (`0..=10`) |
| `presign_ttl_secs` | `u64` | `900` | Maximum/default presigned URL expiration (`60..=604800`) |

### 4.2 Override & Persistence Semantics (`config.toml` + CLI/Env)

1. **`default_profile` + Overlay:**
   - If CLI/Env/.env sets any S3 connection override (`--endpoint-url`, `S3NAV_ENDPOINT_URL`, `AWS_ACCESS_KEY_ID`, etc.):
     - If `default_profile` exists in `config.toml` (or there is a matching `S3NAV_PROFILE_NAME`), Tier 1–3 fields overlay onto that effective default profile at runtime (never mutating `config.toml` on disk!).
     - If `config.toml` has no profiles yet and CLI/Env supplies enough fields for a valid profile (e.g. `endpoint_url` or `region` + credentials or `anonymous=true`), a synthetic runtime profile (`id: "env-default"`, `source: "cli" | "env" | "dotenv"`) is registered as read-only (`writable: false` until saved as a persistent profile or unless persisted explicitly without overriding env flags).
2. **UI Transparency (`ProfileSummary`):**
   - `GET /api/v1/profiles` returns each profile with:
     - `has_secret_access_key: bool` and `has_session_token: bool` (never raw secrets!)
     - `access_key_id_masked`: e.g. `AKIA••••MPLE` (or full `access_key_id` if non-secret? Spec: show masked `AKIA••••MPLE` in list, and non-secret `access_key_id` editable in form; `secret_access_key` and `session_token` are ALWAYS omitted/null in responses).
     - `source`: `"config_file" | "runtime_override"`
     - `overridden_fields`: `HashMap<String, ConfigSource>` (`"cli" | "env" | "dotenv"`) so the UI warns the user whenever an environment variable or CLI flag shadows a `config.toml` setting!
3. **Atomic `config.toml` Write Protocol (UI Connection Persistence):**
   - Protected by an asynchronous in-process `tokio::sync::Mutex<()>` serializing writes.
   - Re-reads / updates the in-memory `FileConfig` model (`[server]`, `[cache]`, `[media]`, `[security]`, `default_profile`, `[[profiles]]`).
   - Serializes via `toml::to_string_pretty`.
   - Writes to `<config_dir>/.config.toml.tmp.<uuid>`, sets POSIX permissions `0600` (`std::os::unix::fs::PermissionsExt`), calls `file.sync_all()`, and atomically renames over `config.toml`.
   - On `PUT /api/v1/profiles/{profile_id}`, if `secret_access_key` is omitted/`null`, the existing stored secret in `config.toml` is preserved; passing `""` clears it (requiring `anonymous: true`).
   - Updates `AppState` profile registry and invalidates cached `aws_sdk_s3::Client`, permission cache, and prefix index cache entries for that `profile_id`.

### 4.3 Fail-Fast Validation Rules

Validation rejects startup or profile save (`422 UNPROCESSABLE_ENTITY` on API save, exit code `2` at boot) when:
- `anonymous == false` and (`access_key_id` is present XOR `secret_access_key` is present) — partial credentials are rejected (`CONFIG_INVALID_CREDENTIALS`).
- `anonymous == false` and both credentials are missing in a manually configured profile (no ambient EC2 IMDS accidental leak!).
- `anonymous == true` and `access_key_id`/`secret_access_key`/`session_token` are non-empty.
- `endpoint_url` scheme is not `http` or `https`, contains credentials (`user:pass@host`), or fails SSRF policy (`allow_metadata_ip == false` blocking `169.254.169.254` / `fd00:ec2::254`, or `allow_private_endpoints == false` blocking RFC1918/loopback/ULA/link-local after DNS resolution).
- `ca_bundle_path` does not exist or cannot be parsed as PEM certificates.
- `root_prefix` contains `..` path segments.

---

## 5. Standard Error Envelope & Observability

### 5.1 Error Envelope (`application/json`)

All non-2xx JSON errors follow one schema:

```json
{
  "error": {
    "code": "S3_ACCESS_DENIED",
    "message": "S3 denied ListObjectsV2 on s3://media-bucket/private/.",
    "status": 403,
    "action": "list_objects",
    "resource": "s3://media-bucket/private/",
    "details": { "s3_code": "AccessDenied" },
    "request_id": "01936a4e-8c1a-7b22-9f4e-..."
  }
}
```

Canonical error codes: `CONFIG_INVALID`, `PROFILE_NOT_FOUND`, `PROFILE_CONFLICT`, `VALIDATION_ERROR`, `S3_ACCESS_DENIED`, `S3_NOT_FOUND`, `S3_CONFLICT`, `S3_TIMEOUT`, `S3_UNREACHABLE`, `S3_INVALID_RANGE`, `SSRF_BLOCKED`, `MEDIA_UNSUPPORTED`, `MEDIA_TOO_LARGE`, `FFMPEG_UNAVAILABLE`, `INTERNAL_ERROR`.

### 5.2 Observability & System Endpoints

- `GET /healthz`: `200 OK` `{ "status": "ok", "version": "0.1.0" }` (always fast, zero external calls).
- `GET /readyz`: Verifies config store initialized, cache dir writable, and `ffmpeg` + `ffprobe` executable (`-version`). Returns `200` `{ "status": "ready", "ffmpeg": true, "ffprobe": true, "version": "..." }` or `503` `{ "status": "degraded", ... }` if media binaries or cache dir fail.
- `GET /api/openapi.json`: Returns OpenAPI 3.1 JSON document.
- `GET /api/v1/system/capabilities`: Exposes `transcode_enabled`, `ffmpeg_available`, `ffprobe_available`, `max_image_thumb_bytes`, `index_max_entries`, `default_profile_id`, `config_path`, `config_writable` for UI feature gating.
- **Profile API Routes:**
  - `GET /api/v1/profiles`
  - `POST /api/v1/profiles` (validates, tests optional, atomically writes `config.toml`, returns `201`)
  - `GET /api/v1/profiles/{profile_id}`
  - `PUT /api/v1/profiles/{profile_id}` (atomic update preserving omitted secrets)
  - `DELETE /api/v1/profiles/{profile_id}` (cannot delete pure runtime-only profile; removes from `config.toml` + drops caches)
  - `POST /api/v1/profiles/{profile_id}/default` (sets `default_profile` in `config.toml`)
  - `POST /api/v1/profiles/{profile_id}/test` (measures latency, tries `ListBuckets` or `HeadBucket(default_bucket)` and reports TLS/path-style/checksum diagnostics)
  - `POST /api/v1/profiles/test-adhoc` (tests unsaved connection parameters before saving; supports `reuse_secret_from_profile_id` for editing existing profiles without re-entering secret!)

---

## 6. Use-Case Test Plan

1. **`test_precedence_cli_over_env_over_dotenv_over_toml`:** Writes `config.toml` + `.env` + sets process `S3NAV_*` / `AWS_*` + passes CLI args, asserting exact winner per field and accurate `overridden_fields` provenance map.
2. **`test_fail_fast_malformed_toml_and_partial_creds`:** Malformed TOML fails boot without modifying the file; half-specified credentials (`access_key_id` without `secret_access_key`) fail validation cleanly.
3. **`test_atomic_toml_persistence_preserves_secrets_and_mode`:** `POST /api/v1/profiles` creates `config.toml` with `0600` permissions; `PUT` omitting `secret_access_key` keeps the existing secret intact; `[server]`/`[cache]` sections stay preserved.
4. **`test_zero_secret_leakage`:** Inspects JSON responses from `GET/POST/PUT /api/v1/profiles`, error responses, OpenAPI docs, and captured `tracing` log buffer to assert `secret_access_key` and `session_token` substrings never appear.
5. **`test_ssrf_guard_blocks_imds_and_respects_private_flag`:** Ensures `http://169.254.169.254` is always rejected by default (`allow_metadata_ip=false`), and `http://127.0.0.1:9000` is allowed when `allow_private_endpoints=true` and rejected when `false`.
6. **`test_s3_client_path_style_and_checksum_compatibility`:** Against local MinIO (or HTTP mock asserting request URL path and checksum headers), confirms `force_path_style=true` formats `/bucket/key` and `request_checksum_calculation=when_required` avoids unsupported CRC trailers on standard `GetObject`/`PutObject`.
