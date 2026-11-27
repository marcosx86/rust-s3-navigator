# `rust-s3-navigator` — Backend Architecture & Specification

> **Status:** Canonical backend specification for `/home/marcos/git/rust-s3-navigator`.
> Frontend specifications live in the sibling UI repository ([`../rust-s3-navigator-ui/SPEC.md`](../rust-s3-navigator-ui/SPEC.md)). Both repositories stay synchronized via [`openapi/openapi.json`](openapi/openapi.json).

## 1. Backend Overview

`rust-s3-navigator` is the Rust/Axum backend powering a single-tenant, containerized, S3-compatible object storage navigator and high-performance media explorer:
- Resolves configuration via a strict 5-tier precedence pipeline (**CLI args > Process Env > `.env` > `config.toml` > Default or Fail**) and persists UI-edited connection profiles atomically (`0600`) to `config.toml`.
- Connects to any S3-compatible provider (AWS S3, MinIO, Cloudflare R2, Ceph RGW, Garage, Backblaze B2, Wasabi) with full SDK parameter exposure (`endpoint_url`, `region`, `force_path_style`, `request_checksum_calculation`, `response_checksum_validation`, STS `session_token`, `anonymous`, custom CA/TLS, timeouts, retries, `root_prefix`, `default_bucket`).
- Evaluates effective bucket/prefix/object permissions through a 3-layer Permission Engine (IAM policy/ACL evaluation, safe non-destructive probes, opt-in write probes & passive `403` learning) and enforces them across all read and write endpoints.
- Implements hybrid Google Picasa-style numbered pagination, SIMD-accelerated WebP image thumbnails with EXIF orientation baking, Range-proxied FFmpeg video posters/storyboards, direct HTTP `206` streaming with an S3 read-ahead ring buffer, `ffprobe` track/sidecar inspection, WebVTT subtitle extraction, and on-the-fly MSE/HLS CMAF (`fMP4`) remuxing.

---

## 2. System Topology & Runtime Data Flow

```text
/home/marcos/git/
├── rust-s3-navigator/      # Backend crate, canonical backend specs (00–05), OpenAPI 3.1 JSON, Compose
└── rust-s3-navigator-ui/   # Sibling React/TypeScript Web UI, Nginx streaming proxy, UI specs (00–02)
```

```text
+-----------------------------------------------------------------------------+
| Sibling Web UI / HTTP Clients (../rust-s3-navigator-ui)                     |
+--------------------------------------+--------------------------------------+
                                       | HTTP/1.1 or HTTP/2 (Range, Streams)
                                       v
+-----------------------------------------------------------------------------+
| Rust Backend Container (debian:bookworm-slim + ffmpeg + ffprobe + rustls)   |
|  - Axum 0.8 + Tower-HTTP + Utoipa OpenAPI 3.1                               |
|  - Config & Profile Store (5-tier precedence + atomic 0600 config.toml)     |
|  - Permission Engine (IAM Policy + ACL + Safe Probes + Opt-in Write Probe)  |
|  - Hybrid Navigator & Picasa Paginator (Moka Index + Bookmark Fallback)     |
|  - Media Pipeline (image + fast_image_resize + kamadak-exif + 2-tier cache) |
|  - Video Engine (S3 Read-Ahead Ring Buffer + Loopback Range Proxy + FFmpeg) |
+----------------------+----------------------------------+-------------------+
                       | HTTPS / HTTP (SigV4 / Anonymous) | Loopback 127.0.0.1:0
                       v                                  v
+--------------------------------------+    +---------------------------------+
| S3-Compatible Object Storage         |    | Internal Ephemeral Range Proxy  |
| (AWS S3, MinIO, R2, Ceph, Garage...) |<---+ (ffmpeg/ffprobe partial reads)  |
+--------------------------------------+    +---------------------------------+
```

---

## 3. Backend Spec-to-Code Map

All backend specs are **implemented and tested**. For frontend specifications, see [`../rust-s3-navigator-ui/SPEC.md`](../rust-s3-navigator-ui/SPEC.md).

| Spec Document | Owned Repository Files |
| :--- | :--- |
| [`SPEC.md`](SPEC.md) | Backend architecture, topology, API surface map, non-negotiables, toolchain & CI conventions |
| [`specs/00-repository-and-toolchain.md`](specs/00-repository-and-toolchain.md) | `Cargo.toml`, `Cargo.lock`, `Dockerfile`, `docker-compose.yml`, `.gitignore`, `.github/workflows/ci.yml`, `openapi/openapi.json`, `tests/common/mod.rs`, `tests/test_toolchain_openapi.rs` |
| [`specs/01-s3-connections-and-config.md`](specs/01-s3-connections-and-config.md) | `.env.example`, `config.example.toml`, `src/main.rs`, `src/lib.rs`, `src/error.rs`, `src/telemetry.rs`, `src/config/*.rs`, `src/s3/*.rs`, `src/api/*.rs`, `tests/test_config_and_profiles.rs` |
| [`specs/02-permissions-engine.md`](specs/02-permissions-engine.md) | `src/permissions/*.rs`, `tests/test_permissions_engine.rs` |
| [`specs/03-navigation-and-picasa-pagination.md`](specs/03-navigation-and-picasa-pagination.md) | `src/navigation/*.rs`, `tests/test_navigation_and_picasa.rs` |
| [`specs/04-media-gallery-and-thumbnails.md`](specs/04-media-gallery-and-thumbnails.md) | `src/media/*.rs`, `tests/test_media_thumbnails.rs` |
| [`specs/05-video-streaming-and-tracks.md`](specs/05-video-streaming-and-tracks.md) | `src/streaming/*.rs`, `tests/test_video_streaming.rs` |

---

## 4. Canonical API Surface Overview

All JSON endpoints share `/api/v1` (except health probes `/healthz`, `/readyz`, and `/api/openapi.json`) and emit structured errors using `ErrorEnvelope` ([`specs/01`](specs/01-s3-connections-and-config.md)).

| Group | Base Routes | Purpose | Spec |
| :--- | :--- | :--- | :--- |
| Health & Docs | `GET /healthz`, `GET /readyz`, `GET /api/openapi.json`, `GET /api/v1/system/capabilities` | Liveness, FFmpeg/config readiness, OpenAPI 3.1 schema, runtime limits | [`specs/01`](specs/01-s3-connections-and-config.md) |
| Profiles | `/api/v1/profiles`, `/api/v1/profiles/{profile_id}`, `.../default`, `.../test`, `.../test-adhoc` | CRUD + persistence to `config.toml`, override visibility, connection test | [`specs/01`](specs/01-s3-connections-and-config.md) |
| Permissions | `/api/v1/profiles/{profile_id}/permissions`, `.../buckets/{bucket}/permissions`, `.../probe`, `.../policy`, `.../acl` | Effective capability matrix, IAM policy & ACL inspection, opt-in write probe | [`specs/02`](specs/02-permissions-engine.md) |
| Navigation & Objects | `/api/v1/profiles/{profile_id}/buckets`, `.../objects`, `.../folders`, `.../object/{metadata,download,tags,presign}`, `.../object`, `.../multipart/*`, `.../objects/{copy,move,delete-batch}` | Picasa numbered pagination, upload/multipart, copy/move/delete, tags, presign | [`specs/03`](specs/03-navigation-and-picasa-pagination.md) |
| Media & Thumbnails | `/api/v1/profiles/{profile_id}/buckets/{bucket}/media/{thumbnail,metadata,folder-cover,storyboard.vtt,storyboard.jpg,preview}` | WebP thumbnails (`sm`/`md`/`lg`), EXIF metadata, folder 2x2 collage, hover sprites | [`specs/04`](specs/04-media-gallery-and-thumbnails.md) |
| Video & HLS | `/api/v1/profiles/{profile_id}/buckets/{bucket}/video/{stream,tracks,subtitles/{track_file},hls/sessions}`, `/api/v1/video/hls/{session_id}/*` | Direct HTTP `206` Range streaming, `ffprobe` tracks, WebVTT, CMAF/fMP4 HLS | [`specs/05`](specs/05-video-streaming-and-tracks.md) |

---

## 5. Architectural Non-Negotiables

1. **Query-Parameter S3 Object Keys:** Object keys MUST be passed via query parameter (`?key=...`) or JSON request body, NEVER as URL path segments/wildcards, preserving keys containing `//`, spaces, `#`, `%`, leading slashes, or Unicode without reverse-proxy normalization corruption.
2. **Strict 5-Tier Configuration Precedence & Fail-Fast:** Configuration MUST resolve strictly in order: **CLI args > Process Env (`S3NAV_*`, `AWS_*` fallback) > `.env` > `config.toml` > Default or Fail**. Malformed TOML or invalid parameters MUST fail startup cleanly; never silently ignore parse errors or overwrite `config.toml`.
3. **Atomic Single-Tenant Profile Persistence (`0600`):** UI connection edits persist atomically to `config.toml` (in-process mutex + temp file in the same directory + `0600` permissions + `fsync` + atomic `rename`), preserving non-profile config sections and never clobbering stored secrets when update payloads pass `null`/empty placeholders.
4. **Zero Secret Leakage:** `secret_access_key` and `session_token` MUST NEVER appear in HTTP responses, OpenAPI examples, error payloads, or structured `tracing` logs.
5. **Full Permission Spectrum Gated by Engine:** Backend handlers enforce the Permission Evaluation Engine across all read, write, tag, presign, and delete operations; any live `403 AccessDenied` immediately updates cached denials and returns `403 S3_ACCESS_DENIED`.
6. **Container-Ready Media Runtime (`rustls` + Shipped FFmpeg):** The backend runtime image (`debian:bookworm-slim`) ships `ffmpeg`, `ffprobe`, `ca-certificates`, and `tzdata`, runs as non-root UID `10001`, binds `/config` and `/cache` volumes, verifies binaries on `/readyz` and health via `--healthcheck`, and compiles HTTP/AWS TLS with `rustls` (zero runtime `libssl` drift).
7. **Zero Full-File Video Downloads for Inspection or Streaming:** `ffprobe`, poster thumbnails, hover storyboards, subtitle extraction, and video playback fetch via HTTP byte ranges (through a loopback-only `127.0.0.1:0` authenticated Range proxy for FFmpeg or an aligned-chunk read-ahead ring buffer for direct streaming), never downloading whole multi-GB objects into RAM or disk.
8. **Bounded Resource & Concurrency Quotas:** Prefix index cache (`index_max_entries`), thumbnail disk cache (`thumbnail_cache_max_mb`), HLS remux disk cache (`remux_cache_max_mb`), streaming read-ahead RAM (`stream_cache_max_mb`), image decode ceiling (`max_image_thumb_bytes`), and FFmpeg processes (`ffmpeg_max_concurrency`, default `2`) enforce hard upper bounds and single-flight request deduplication.

---

## 6. Toolchain, CI & Execution Conventions

- **Toolchain:** Rust `1.94+` (Edition `2024`), `cargo`, `clippy`, `rustfmt`, plus `ffmpeg` / `ffprobe` on `PATH` for media tests.
- **Verification commands (run before every backend commit):**
  - `cargo fmt --check`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo test` (runs against embedded mock S3 in `tests/common/mod.rs`)
  - `cargo run -- --export-openapi openapi/openapi.json` (whenever API routes or DTOs change; followed by `pnpm run gen:api` in `../rust-s3-navigator-ui`)
- **Container & Compose:**
  - `docker build -t rust-s3-navigator-backend:local .`
  - `docker compose --profile dev up --build` (runs `backend`, `ui`, and seeded `minio`)
- **CI Pipeline ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)):**
  - Runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (with `ffmpeg` installed), and `cargo audit` on `main` pushes and daily `03:00 UTC` schedule.
  - Builds and pushes multi-arch (`linux/amd64`, `linux/arm64`) images to `ghcr.io` with `no-cache` on scheduled daily security rebuilds.
- **Sibling UI Toolchain & Verification:** See [`../rust-s3-navigator-ui/SPEC.md`](../rust-s3-navigator-ui/SPEC.md).
