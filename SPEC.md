# `rust-s3-navigator` — Foundational Architecture & Specification

> **Status:** Confirmed Phase A architecture (v1.0). Canonical specification for `/home/marcos/git/rust-s3-navigator` and its sibling UI repository `/home/marcos/git/rust-s3-navigator-ui`.

## 1. Project Overview

`rust-s3-navigator` is a single-tenant, containerized, S3-compatible object storage navigator and high-performance media explorer composed of two decoupled sibling repositories:

1. **Rust Backend (`/home/marcos/git/rust-s3-navigator`):**
   - Resolves configuration via a strict 5-tier precedence pipeline (**CLI args > Process Env > `.env` > `config.toml` > Default or Fail**) and persists UI-edited connection profiles atomically to `config.toml`.
   - Connects to any S3-compatible provider (AWS S3, MinIO, Cloudflare R2, Ceph RGW, Garage, Backblaze B2, Wasabi) with full SDK parameter exposure (`endpoint_url`, `region`, `force_path_style`, `request_checksum_calculation`, `response_checksum_validation`, STS `session_token`, `anonymous`, custom CA/TLS, timeouts, retries, `root_prefix`, `default_bucket`).
   - Evaluates the full spectrum of effective bucket/prefix/object permissions through a 3-layer Permission Engine (IAM policy/ACL evaluation, safe non-destructive probes, opt-in write probes & passive `403` learning) and enforces them across all read and write endpoints.
   - Implements hybrid Google Picasa-style numbered pagination, SIMD-accelerated WebP image thumbnails with EXIF orientation baking, Range-proxied FFmpeg video posters/storyboards, direct HTTP `206` streaming with an S3 read-ahead ring buffer, `ffprobe` track/sidecar inspection, WebVTT subtitle extraction, and on-the-fly MSE/HLS CMAF (`fMP4`) remuxing.
2. **Web UI Frontend (`/home/marcos/git/rust-s3-navigator-ui`):**
   - Built on the LTS frontend stack (Node 22 LTS + `pnpm` + Vite + React 19 + TypeScript strict + Tailwind CSS v4 + TanStack Query v5 + `hls.js` + `lucide-react` + Vitest + Playwright).
   - Consumes the backend's generated OpenAPI 3.1 contract (`openapi-typescript`) with zero hand-drifted DTOs.
   - Delivers a full bucket/prefix navigator, permission inspector, upload/move/copy/delete workflows gated by the permission engine, classic Google Picasa numbered pagination, continuous Picasa zoom slider, gallery lightbox with bottom filmstrip, and a YouTube-grade video player built on a real HTML5 `<video>` element for full browser-native and extension compatibility.

---

## 2. System Architecture & Repository Topology (Plan B)

### 2.1 Dual Sibling Repositories

To avoid a monolithic "Megazord" repository while keeping strict specification sync:

| Repository Path | Responsibility |
| :--- | :--- |
| `/home/marcos/git/rust-s3-navigator` | Canonical `SPEC.md`, `specs/00`–`07`, Rust backend (`src/`, `tests/`), backend `Dockerfile`, `docker-compose.yml`, OpenAPI 3.1 schema export (`openapi/openapi.json`), root `.env.example`, `config.example.toml` |
| `/home/marcos/git/rust-s3-navigator-ui` | React/TypeScript Web UI (`src/`, `tests/`, `e2e/`), `package.json`, `pnpm-lock.yaml`, UI `Dockerfile`, `nginx.conf`, `.env.example`, `GEMINI.md` linking back to canonical specs |

### 2.2 Runtime Data Flow

```text
+-----------------------------------------------------------------------------+
| Browser (React 19 + TanStack Query + hls.js + Native HTML5 <video>)         |
+--------------------------------------+--------------------------------------+
                                       | HTTP/1.1 or HTTP/2 (Range, Streams)
                                       v
+-----------------------------------------------------------------------------+
| Nginx UI Container (nginx:1.27-alpine, proxy_buffering off)                 |
|  - Serves static SPA bundle (/usr/share/nginx/html)                         |
|  - Proxies /api/* & /healthz & /readyz -> backend:8080                      |
+--------------------------------------+--------------------------------------+
                                       |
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

## 3. Spec-to-Code Map

| Spec Document | Owned Repository Files |
| :--- | :--- |
| `SPEC.md` | Foundational architecture, repository topology, API map, non-negotiables, toolchain conventions |
| `specs/00-repository-and-toolchain.md` | `Cargo.toml`, `Cargo.lock`, `Dockerfile`, `docker-compose.yml`, `.gitignore`, `openapi/openapi.json`, `../rust-s3-navigator-ui/package.json`, `../rust-s3-navigator-ui/Dockerfile`, `../rust-s3-navigator-ui/nginx.conf`, `tests/test_toolchain_openapi.rs` |
| `specs/01-s3-connections-and-config.md` | `.env.example`, `config.example.toml`, `src/main.rs`, `src/lib.rs`, `src/error.rs`, `src/telemetry.rs`, `src/config/*.rs`, `src/s3/*.rs`, `src/api/*.rs`, `tests/test_config_and_profiles.rs` |
| `specs/02-permissions-engine.md` | `src/permissions/*.rs`, `tests/test_permissions_engine.rs` |
| `specs/03-navigation-and-picasa-pagination.md` | `src/navigation/*.rs`, `tests/test_navigation_and_picasa.rs` |
| `specs/04-media-gallery-and-thumbnails.md` | `src/media/*.rs`, `tests/test_media_thumbnails.rs` |
| `specs/05-video-streaming-and-tracks.md` | `src/streaming/*.rs`, `tests/test_video_streaming.rs` |
| `specs/06-ui-navigator-and-picasa-gallery.md` | `../rust-s3-navigator-ui/src/api/*`, `../rust-s3-navigator-ui/src/components/*`, `../rust-s3-navigator-ui/src/features/{profiles,browser,gallery,permissions,uploads}/*`, `../rust-s3-navigator-ui/tests/*`, `../rust-s3-navigator-ui/e2e/*` |
| `specs/07-ui-youtube-grade-video-player.md` | `../rust-s3-navigator-ui/src/features/player/*`, `../rust-s3-navigator-ui/tests/player/*`, `../rust-s3-navigator-ui/e2e/player.spec.ts` |

---

## 4. Canonical API Surface Overview

All JSON endpoints share `/api/v1` (except Kubernetes/container probes `/healthz`, `/readyz`, and `/api/openapi.json`) and emit structured errors using `ErrorEnvelope` (`specs/01`).

| Group | Base Routes | Purpose | Spec |
| :--- | :--- | :--- | :--- |
| Health & Docs | `GET /healthz`, `GET /readyz`, `GET /api/openapi.json`, `GET /api/v1/system/capabilities` | Liveness, FFmpeg/config readiness, OpenAPI 3.1 schema, runtime limits | `specs/01` |
| Profiles | `/api/v1/profiles`, `/api/v1/profiles/{profile_id}`, `.../default`, `.../test`, `.../test-adhoc` | CRUD + persistence to `config.toml`, override visibility, connection test | `specs/01` |
| Permissions | `/api/v1/profiles/{profile_id}/permissions`, `.../buckets/{bucket}/permissions`, `.../probe`, `.../policy`, `.../acl` | Effective capability matrix, IAM policy & ACL inspection, opt-in write probe | `specs/02` |
| Navigation & Objects | `/api/v1/profiles/{profile_id}/buckets`, `.../objects`, `.../folders`, `.../object/{metadata,download,tags,presign}`, `.../object`, `.../multipart/*`, `.../objects/{copy,move,delete-batch}` | Picasa numbered pagination, upload/multipart, copy/move/delete, tags, presign | `specs/03` |
| Media & Thumbnails | `/api/v1/profiles/{profile_id}/buckets/{bucket}/media/{thumbnail,metadata,folder-cover,storyboard.vtt,storyboard.jpg,preview}` | WebP thumbnails (`sm`/`md`/`lg`), EXIF metadata, folder 2x2 collage, hover sprites | `specs/04` |
| Video & HLS | `/api/v1/profiles/{profile_id}/buckets/{bucket}/video/{stream,tracks,subtitles/{track_id}.vtt,hls/sessions}`, `/api/v1/video/hls/{session_id}/*` | Direct HTTP `206` Range streaming, `ffprobe` tracks, WebVTT, CMAF/fMP4 HLS | `specs/05` |

---

## 5. Architectural Non-Negotiables

1. **Query-Parameter S3 Object Keys:** Object keys MUST be passed via query parameter (`?key=...`) or JSON request body, NEVER as URL path segments/wildcards, preserving keys containing `//`, spaces, `#`, `%`, leading slashes, or Unicode without reverse-proxy path normalization corruption.
2. **Strict 5-Tier Configuration Precedence & Fail-Fast:** Configuration MUST resolve strictly in order: **CLI args > Process Env (`S3NAV_*`, `AWS_*` fallback) > `.env` > `config.toml` > Default or Fail**. Malformed TOML or invalid parameters MUST fail startup cleanly; never silently ignore parse errors or overwrite `config.toml`.
3. **Atomic Single-Tenant Profile Persistence (`0600`):** UI connection edits persist atomically to `config.toml` (in-process mutex + temp file in the same directory + `0600` permissions + `fsync` + atomic `rename`), preserving non-profile config sections and never clobbering stored secrets when update payloads pass `null`/empty placeholders.
4. **Zero Secret Leakage:** `secret_access_key` and `session_token` MUST NEVER appear in HTTP responses, OpenAPI examples, error payloads, or structured `tracing` logs.
5. **Full Permission Spectrum Gated by Engine:** Both backend handlers and frontend controls MUST enforce the Permission Evaluation Engine across all read, write, tag, presign, and delete operations; any live `403 AccessDenied` immediately updates cached denials and returns `403 S3_ACCESS_DENIED`.
6. **Container-Ready Media Runtime (`rustls` + Shipped FFmpeg):** The backend runtime image (`debian:bookworm-slim`) MUST ship `ffmpeg`, `ffprobe`, `ca-certificates`, and `tzdata`, run as non-root UID `10001`, bind `/config` and `/cache` volumes, verify binaries on `/readyz`, and compile AWS/HTTP TLS with `rustls` (zero runtime `libssl` drift).
7. **Zero Full-File Video Downloads for Inspection or Streaming:** `ffprobe`, poster thumbnails, hover storyboards, subtitle extraction, and video playback MUST fetch via HTTP byte ranges (through a loopback-only `127.0.0.1:0` authenticated Range proxy for FFmpeg or an aligned-chunk read-ahead ring buffer for direct streaming), never downloading whole multi-GB objects into RAM or disk.
8. **Bounded Resource & Concurrency Quotas:** Prefix index cache (`index_max_entries`), thumbnail disk cache (`thumbnail_cache_max_mb`), HLS remux disk cache (`remux_cache_max_mb`), streaming read-ahead RAM (`stream_cache_max_mb`), image decode ceiling (`max_image_thumb_bytes`), and FFmpeg processes (`ffmpeg_max_concurrency`, default `2`) MUST enforce hard upper bounds and single-flight request deduplication.
9. **Browser-Native `<video>` First:** The UI player MUST render a real DOM `<video>` element supporting Direct Range and MSE (`hls.js`) transports alongside standard browser APIs (Picture-in-Picture, Media Session, Fullscreen, `<track>`, `getVideoPlaybackQuality`, `requestVideoFrameCallback`, `preservesPitch`) so both native capabilities and browser extensions work seamlessly.

---

## 6. Toolchain & Execution Conventions

### 6.1 Backend (`/home/marcos/git/rust-s3-navigator`)
- **Toolchain:** Rust `1.99+` (Edition `2024`), `cargo`, `clippy`, `rustfmt`.
- **Verification commands (run before every backend commit):**
  - `cargo fmt --check`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo test` (integration tests requiring S3 run automatically against local MinIO when configured or embedded mock S3 server)
  - `cargo run -- --export-openapi openapi/openapi.json` (whenever API schemas/routes change)
- **Container build & dev stack:**
  - `docker build -t rust-s3-navigator-backend:local .`
  - `docker compose --profile dev up --build` (runs `backend`, `ui`, and seeded `minio`)

### 6.2 Frontend (`/home/marcos/git/rust-s3-navigator-ui`)
- **Toolchain:** Node `22 LTS`, `pnpm` `10+/11+`, Vite, React `19`, TypeScript (strict), Tailwind CSS `v4`, TanStack Query `v5`, `hls.js`, Vitest, Playwright.
- **Verification commands (run before every UI commit):**
  - `pnpm run gen:api` (syncs `src/api/schema.d.ts` from `../rust-s3-navigator/openapi/openapi.json`)
  - `pnpm run typecheck`
  - `pnpm run lint`
  - `pnpm test` (Vitest unit & component suite)
  - `pnpm run build`
  - `pnpm run test:e2e` (Playwright browser tests when UI/player flows change)

## 7. CI/CD & Container Publishing

- **Workflow:** `.github/workflows/ci.yml`
- **Triggers:**
  - `workflow_dispatch` (manual dispatch)
  - `push` to `main`
  - `schedule` (`0 3 * * *` UTC daily security rebuild)
- **Pipeline:**
  1. `check`: Runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
  2. `audit`: Runs `rustsec/audit-check` against `Cargo.lock`.
  3. `docker`: Builds `Dockerfile` for `linux/amd64` and `linux/arm64` and pushes to `ghcr.io/<owner>/<repo>` (`latest`, branch-name, and `sha-*` tags), using `no-cache` and `pull: true` on scheduled runs to pick up base image and OS security updates.
