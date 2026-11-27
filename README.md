# `rust-s3-navigator`

A single-tenant, containerized, S3-compatible object storage explorer and high-performance media navigator written in **Rust (Axum)**, paired with a sibling **React + TypeScript** Web UI ([`rust-s3-navigator-ui`](../rust-s3-navigator-ui)).

Built to feel snappy on AWS S3, MinIO, Cloudflare R2, Ceph RGW, Garage, Backblaze B2, and Wasabi alike—featuring a 3-layer permission engine, classic Google Picasa-style numbered pagination and folder collages, SIMD-accelerated WebP thumbnails with EXIF inspection, and zero-full-download HTTP `206` / CMAF HLS video streaming pipelines.

---

## Project Layout & Implementation Status

`rust-s3-navigator` uses a **dual sibling repository** layout (no monolithic repo), with backend specs anchored here and frontend specs owned by the UI repository:

| Repository | Responsibility | Status |
| :--- | :--- | :--- |
| **`rust-s3-navigator`** *(this repo)* | Backend specs (`SPEC.md`, `specs/00`–`05`), Rust backend (`src/`, `tests/`), OpenAPI 3.1 contract (`openapi/openapi.json`), backend container, `docker-compose.yml` | **Implemented & tested (`specs/00`–`05`)** |
| [**`rust-s3-navigator-ui`**](../rust-s3-navigator-ui) | Web UI (`React 19`, `Vite`, `Tailwind v4`, `TanStack Query v5`, `hls.js`), UI specs (`SPEC.md`, `specs/00`–`02`), Vitest & Playwright suites, Nginx streaming container | **Navigator & Picasa Gallery implemented (`specs/00`–`01`)**; YouTube-grade player UI planned (`specs/02`) |

<details>
<summary>Detailed specification roadmap across both repositories</summary>

| Spec | Scope | Repo | Status |
| :--- | :--- | :--- | :--- |
| [`specs/00`](specs/00-repository-and-toolchain.md) | Backend repo coordination, Rust crate baseline, Docker/Compose, CI, OpenAPI export | Backend | Implemented |
| [`specs/01`](specs/01-s3-connections-and-config.md) | 5-tier config precedence, atomic `config.toml` profile persistence, S3 client factory | Backend | Implemented |
| [`specs/02`](specs/02-permissions-engine.md) | 3-layer S3 permission evaluation (IAM Policy, ACL, probes, passive `403` learning) | Backend | Implemented |
| [`specs/03`](specs/03-navigation-and-picasa-pagination.md) | Prefix indexing, hybrid Picasa numbered pagination, CRUD, multipart, tags, presign | Backend | Implemented |
| [`specs/04`](specs/04-media-gallery-and-thumbnails.md) | WebP thumbnails (`sm`/`md`/`lg`), EXIF, folder 2x2 covers, hover storyboards, 2-tier cache | Backend | Implemented |
| [`specs/05`](specs/05-video-streaming-and-tracks.md) | Aligned read-ahead HTTP `206` ring buffer, `ffprobe` tracks, WebVTT subtitles, CMAF HLS | Backend | Implemented |
| [`ui specs/00`](../rust-s3-navigator-ui/specs/00-ui-toolchain-and-container.md) | Node 22/pnpm/React/Vite toolchain, OpenAPI client gen, Nginx streaming proxy & UI CI | UI | Implemented |
| [`ui specs/01`](../rust-s3-navigator-ui/specs/01-navigator-and-picasa-gallery.md) | Profile drawer, permission gating UI, Picasa gallery, zoom slider, lightbox & uploads | UI | Implemented |
| [`ui specs/02`](../rust-s3-navigator-ui/specs/02-youtube-grade-video-player.md) | YouTube-grade `<video>` player (buffer meter, stats, precision speed, loop, tracks) | UI | Planned next |

</details>

---

## Key Capabilities

- **Full S3-Compatible Connection Matrix & Persistence:** Configure `endpoint_url`, `region`, `force_path_style`, `request_checksum_calculation` / `response_checksum_validation` (`when_required` for broadest MinIO/R2/Ceph compatibility or `when_supported`), temporary STS `session_token`, `anonymous` public buckets, custom CA bundle or self-signed TLS bypass, timeouts, retries, `root_prefix`, and `default_bucket`. UI edits persist atomically to `config.toml` (`0600` permissions) without overwriting existing stored secrets when blank.
- **3-Layer Permission Evaluation Engine:** Evaluates effective capabilities (`head_bucket`, `list_objects`, `read_object`, `read_object_tags`, `presign_get`, `write_object`, `write_object_tags`, `delete_object`, `copy_object`, `rename_or_move`, `presign_put`) by combining bucket policy/ACL inspection, safe read probes, opt-in non-destructive write probes, and immediate passive learning on any `403 AccessDenied`.
- **Google Picasa-Style Media Navigation:** Prefix browsing backed by a bounded `moka` directory index (with direct S3 bookmark fallback), search/media filtering, sorting, recursive prefix deletion guards, server-side copy/move, batch delete, object tagging, and presigned URLs.
- **High-Speed Media & Thumbnail Pipeline:** SIMD-accelerated WebP thumbnail generation (`image` + `fast_image_resize` + `kamadak-exif` EXIF orientation baking) for images, loopback Range-proxied `ffmpeg` poster frames & VTT hover storyboards for videos, and a bounded 2-tier memory/disk cache.
- **Zero-Full-Download Video Engine (Backend Ready):** Streams multi-GB video via an aligned read-ahead chunk ring buffer (`2 MiB` default chunks + prefetch), inspects container audio/subtitle tracks and external `.vtt`/`.srt` sidecars with `ffprobe`, extracts WebVTT captions, and remuxes non-native containers into CMAF `fMP4` HLS sessions on disk (`tokio` + `ffmpeg`).

---

## Architecture & Runtime Data Flow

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

Clone **both repositories into the same parent directory** so `docker-compose.yml` and OpenAPI sync scripts work out of the box:

```text
workspace/
├── rust-s3-navigator/      # This repository (backend, backend specs 00–05, OpenAPI)
└── rust-s3-navigator-ui/   # Sibling UI repository (React SPA, UI specs 00–02, Vitest/Playwright)
```

---

## Quick Start

### Option A: Docker Compose (Recommended for Trying Everything Quickly)

Ensure Docker Engine / Docker Compose is installed and both sibling repos live side by side (`rust-s3-navigator/` and `rust-s3-navigator-ui/`).

1. **Start the full development stack with a local seeded MinIO instance:**

   ```bash
   docker compose --profile dev up --build
   ```

   This starts:
   - **Web UI (Nginx):** [http://localhost:3000](http://localhost:3000)
   - **Rust Backend & OpenAPI Docs (`openapi.json`):** [http://localhost:8080/api/openapi.json](http://localhost:8080/api/openapi.json) (`GET /healthz`, `GET /readyz`)
   - **MinIO S3 API & Console:** [http://localhost:9000](http://localhost:9000) / [http://localhost:9001](http://localhost:9001)
   - **Default MinIO dev credentials:** `minioadmin` / `minioadmin123`, pre-seeded by `minio-init` with buckets `media-test`, `readonly-test`, and `public-test` (anonymous download).
   - Once opened in the browser, add or select a profile pointing to `http://minio:9000` (inside Compose) with `Force Path Style` enabled.

2. **Start without MinIO (connecting to existing AWS S3 / R2 / MinIO / Ceph):**

   ```bash
   docker compose up --build
   ```

### Option B: Local Native Development

#### Prerequisites
- **Rust toolchain:** `rustup` with Rust `1.94+` (Edition `2024`), `rustfmt`, `clippy`
- **Media binaries (on `PATH`):** `ffmpeg` and `ffprobe` (required by `/readyz`, video thumbnails/storyboards, track probing, and HLS remuxing)
- **Frontend toolchain (in sibling UI repo):** Node `22 LTS` + `pnpm`

#### Steps

```bash
# 1. Create local runtime configuration (gitignored — never commit config.toml or .env)
cp config.example.toml config.toml
cp .env.example .env   # Optional: set S3NAV_* overrides

# 2. Validate 5-tier config resolution before running
cargo run -- --validate-config

# 3. Run the backend API server (default: http://0.0.0.0:8080)
cargo run -- --config ./config.toml
```

Then in a second terminal, launch the sibling UI dev server (see [`../rust-s3-navigator-ui/README.md`](../rust-s3-navigator-ui/README.md)):

```bash
cd ../rust-s3-navigator-ui
pnpm install
pnpm run gen:api
pnpm run dev
# Open http://localhost:5173
```

---

## Configuration & 5-Tier Precedence

Settings resolve strictly from **highest to lowest precedence**:

1. **CLI flags** (`--listen-addr`, `--config`, `--endpoint-url`, `--region`, `--access-key-id`, ...)
2. **Process environment variables** (`S3NAV_*`, with standard `AWS_*` fallback)
3. **`.env` file** (loaded non-overwriting via `dotenvy`, override location via `--dotenv-path` or `S3NAV_DOTENV_PATH`)
4. **`config.toml`** (resolved via `--config` / `S3NAV_CONFIG_PATH`, defaults to `./config.toml`)
5. **Built-in safe defaults or fail-fast validation error**

When you edit profiles in the UI, changes write atomically (temp file -> `0600` permissions -> `fsync` -> rename) back to `config.toml` while preserving non-profile sections. Any field currently overridden at runtime by CLI, Env, or `.env` keeps working cleanly without clobbering `config.toml`—and the UI displays explicit `CLI` / `ENV` / `.env` override badges.

> **Security:** Never commit `.env` or `config.toml` to git. `secret_access_key` and `session_token` are redacted in all logs, error envelopes, and API responses.

### Common Provider Profiles (`config.example.toml`)

See [config.example.toml](config.example.toml) and [.env.example](.env.example) for all options:

| Provider | `endpoint_url` | `force_path_style` | Checksum Mode | Notes |
| :--- | :--- | :--- | :--- | :--- |
| **AWS S3** | *(empty)* | `false` | `when_required` | Supports virtual-hosted style and optional `session_token` |
| **MinIO (Local / LAN)** | `http://127.0.0.1:9000` | `true` | `when_required` | Requires `security.allow_private_endpoints = true` for private/RFC1918 hosts |
| **Cloudflare R2** | `https://<account-id>.r2.cloudflarestorage.com` | `true` | `when_required` | Set `region = "auto"` |
| **Anonymous Public Bucket** | Provider endpoint | `true` or `false` | `when_required` | Set `anonymous = true` and `default_bucket = "..."` |

### Useful CLI Flags

Run `cargo run -- --help` for the complete flag list:

| Flag | Purpose |
| :--- | :--- |
| `--validate-config` | Resolve all 5 configuration tiers, print a redacted summary, and exit |
| `--healthcheck` | Probe local `GET /healthz` on the configured listen address and exit `0` if healthy |
| `--export-openapi <PATH>` | Write the OpenAPI 3.1 JSON schema (e.g. `openapi/openapi.json`) and exit cleanly |
| `--config <PATH>` | Path to `config.toml` (also `S3NAV_CONFIG_PATH`) |
| `--dotenv-path <PATH>` | Path to `.env` (also `S3NAV_DOTENV_PATH`) |
| `--cache-dir <DIR>` | Override thumbnail, HLS remux, and media cache root directory |
| `--allow-private-endpoints [true\|false]` | Allow connecting to localhost/private-network S3 endpoints (`minio`, LAN, Docker network) |

---

## API Overview & OpenAPI Workflow

All endpoints serve under `/api/v1` (except `/healthz`, `/readyz`, and `/api/openapi.json`).

> **Important API Design Rule:** S3 object keys are always passed via query parameter (`?key=...`) or JSON request body—**never** as URL path segments—so object keys containing spaces, `//`, `#`, `%`, or Unicode pass safely through reverse proxies without normalization bugs.

| Group | Example Routes | Description |
| :--- | :--- | :--- |
| **Health & Schema** | `GET /healthz`, `GET /readyz`, `GET /api/openapi.json`, `GET /api/v1/system/capabilities` | Process liveness, FFmpeg/config readiness, live OpenAPI 3.1 spec, server quotas |
| **Profiles** | `/api/v1/profiles`, `.../profiles/{profile_id}`, `.../default`, `.../test`, `.../test-adhoc` | Profile CRUD persisted to `config.toml`, override inspection, live `ListBuckets`/`HeadBucket` tests |
| **Permissions** | `.../permissions`, `.../permissions/probe`, `.../policy`, `.../acl` | Cached effective capability matrix, IAM policy & ACL inspection, opt-in write probe |
| **Navigation & Objects** | `.../buckets`, `.../objects`, `.../folders`, `.../object/{metadata,download,tags,presign}`, `.../object`, `.../multipart/*`, `.../objects/{copy,move,delete-batch}` | Numbered Picasa pagination, single/multipart uploads, server-side copy/move, recursive folder delete, tags, presigned URLs |
| **Media & Thumbnails** | `.../media/{thumbnail,metadata,folder-cover,storyboard.vtt,storyboard.jpg,preview}` | WebP thumbnails (`sm`/`md`/`lg`), EXIF metadata, 2x2 folder collages, video storyboards |
| **Video & HLS** | `.../video/{stream,tracks,subtitles/{track_file},hls/sessions}`, `/api/v1/video/hls/{session_id}/*` | Byte-range HTTP `206` streaming, `ffprobe` streams & sidecars, WebVTT subtitles, on-demand CMAF HLS |

Whenever backend request/response schemas or routes change, re-export [openapi/openapi.json](openapi/openapi.json) and sync TypeScript types in the sibling UI repo:

```bash
# In rust-s3-navigator
cargo run -- --export-openapi openapi/openapi.json

# In ../rust-s3-navigator-ui
pnpm run gen:api
```

---

## Repository Structure & Documentation

```text
rust-s3-navigator/
├── SPEC.md                          # Backend architecture, runtime diagram, non-negotiables
├── GEMINI.md                        # Spec-driven development, testing & commit conventions
├── specs/                           # Authoritative backend specifications (00 through 05)
├── openapi/openapi.json             # Exported OpenAPI 3.1 specification (consumed by UI)
├── Cargo.toml / Cargo.lock          # Rust Edition 2024 crate & dependency lockfile
├── config.example.toml              # Template TOML configuration & profile presets
├── .env.example                     # Template S3NAV_* environment variables
├── Dockerfile / docker-compose.yml  # Bookworm runtime (ffmpeg + rustls + UID 10001) & dev stack
├── src/
│   ├── main.rs / lib.rs             # CLI dispatch (--validate-config, --healthcheck, --export-openapi), Axum router
│   ├── error.rs / telemetry.rs      # Structured ErrorEnvelope & tracing setup (with secret redaction)
│   ├── api/                         # OpenAPI router assembly, health/readiness, system capabilities
│   ├── config/                      # 5-tier config loader, CLI parser, atomic config.toml profile store
│   ├── s3/                          # AWS SDK S3 client factory, rustls connector, SSRF/private endpoint guard
│   ├── permissions/                 # Policy evaluator, ACL parser, probes, TTL permission cache & routes
│   ├── navigation/                  # Moka prefix indexer, hybrid Picasa paginator, CRUD & multipart routes
│   ├── media/                       # WebP thumbs, EXIF parser, loopback Range proxy, storyboard & 2-tier cache
│   └── streaming/                   # Aligned read-ahead Range ring buffer, ffprobe tracks, WebVTT & CMAF HLS
└── tests/
    ├── common/mod.rs                # Embedded stateful HTTP S3 mock server & test app helpers
    ├── test_toolchain_openapi.rs    # CLI flags & OpenAPI export parity verification
    ├── test_config_and_profiles.rs  # Precedence tiers, atomic writes, secret preservation
    ├── test_permissions_engine.rs   # Policy/ACL/probe evaluation & live 403 learning
    ├── test_navigation_and_picasa.rs# Pagination, sorting/filtering, multipart/copy/move/delete/tags
    ├── test_media_thumbnails.rs     # Image EXIF/WebP thumbs, video posters, storyboards, cache eviction
    └── test_video_streaming.rs      # HTTP 206 read-ahead, ffprobe tracks, WebVTT subtitles, HLS CMAF
```

---

## Development, Testing & Container Build

### Verification Suite

`cargo test` spins up an embedded stateful mock S3 server in [tests/common/mod.rs](tests/common/mod.rs) and generates synthetic media fixtures with `ffmpeg`, so the full backend test suite runs standalone with no external AWS account needed:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

### Container Build

The [Dockerfile](Dockerfile) builds a stripped release binary in `rust:1-bookworm` and packages it into `debian:bookworm-slim` alongside `ffmpeg`, `ca-certificates`, and `tzdata` running as non-root UID `10001` with `/config` and `/cache` volumes and a built-in `--healthcheck`:

```bash
docker build -t rust-s3-navigator-backend:local .
```

---

## Troubleshooting for Newcomers

- **`GET /readyz` reports FFmpeg/FFprobe unavailable:** Install `ffmpeg` (which provides both `ffmpeg` and `ffprobe` on `PATH`), or set `S3NAV_FFMPEG_PATH` / `S3NAV_FFPROBE_PATH` in `.env` or `config.toml`. Image browsing still works, while video thumbnails, track detection, and HLS require `ffmpeg`/`ffprobe`.
- **Blocked connection to localhost / Docker MinIO (`SSRF` / private IP guard):** Ensure `allow_private_endpoints = true` in `config.toml` (`[security]`) or `S3NAV_ALLOW_PRIVATE_ENDPOINTS=true`. Keep `allow_metadata_ip = false` to block link-local cloud IMDS endpoints (`169.254.169.254`).
- **Signatures or path errors on MinIO, R2, or Ceph RGW:** Enable `force_path_style = true` and set `request_checksum_calculation = "when_required"` and `response_checksum_validation = "when_required"`.
- **Browser CORS errors during local Vite development:** Confirm `server.cors_allowed_origins` in `config.toml` (or `S3NAV_CORS_ALLOWED_ORIGINS`) includes `http://localhost:5173` / `http://127.0.0.1:5173`.
- **TLS / Self-signed certificate errors in homelab S3:** Supply your root cert via `ca_bundle_path` in the profile, or enable `allow_insecure_tls = true` only for trusted dev instances.

---

## Contributing & License

- Follow [SPEC.md](SPEC.md) and [GEMINI.md](GEMINI.md): discuss behavioral or contract changes before updating `specs/`, export [openapi/openapi.json](openapi/openapi.json) when API routes or DTOs change, include automated tests, and verify formatting, Clippy, and `cargo test` before committing.
- Licensed under `MIT OR Apache-2.0` (see [Cargo.toml](Cargo.toml)).
