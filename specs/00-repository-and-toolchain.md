# `specs/00-repository-and-toolchain.md` — Repository Topology, Toolchains & Container Runtime

## 1. Purpose & Owned Files

Defines the dual sibling repository architecture (Plan B), Rust & Node LTS dependency baselines, OpenAPI 3.1 contract synchronization, multi-stage container builds (`ffmpeg` / `ffprobe` runtime), and `docker-compose.yml` local development/test orchestration.

### Owned Files
- **Backend repository (`/home/marcos/git/rust-s3-navigator`):**
  - `.gitignore`
  - `Cargo.toml`, `Cargo.lock`
  - `Dockerfile`
  - `docker-compose.yml`
  - `openapi/openapi.json`
  - `tests/common/mod.rs`, `tests/test_toolchain_openapi.rs`
- **Sibling UI repository (`/home/marcos/git/rust-s3-navigator-ui`):**
  - `GEMINI.md`, `README.md`, `.gitignore`, `.env.example`
  - `package.json`, `pnpm-lock.yaml`, `tsconfig.json`, `vite.config.ts`
  - `Dockerfile`, `nginx.conf`

---

## 2. Dual Sibling Repository Topology (Plan B)

The backend and frontend live in two independent Git repositories side-by-side in the same parent workspace:

```text
/home/marcos/git/
├── rust-s3-navigator/          # Canonical SPEC.md, specs/00..07, Rust backend, Compose, OpenAPI JSON
└── rust-s3-navigator-ui/       # LTS React + TypeScript UI, Nginx image, Vitest + Playwright tests
```

### Cross-Repository Coordination Rules
1. `rust-s3-navigator` owns `SPEC.md`, `specs/*.md`, and `openapi/openapi.json`.
2. Whenever backend API DTOs or routes change, `cargo run -- --export-openapi openapi/openapi.json` MUST be executed before committing the backend changes.
3. The UI repository consumes `../rust-s3-navigator/openapi/openapi.json` via `pnpm run gen:api` (`openapi-typescript`) to regenerate `src/api/schema.d.ts` (or falls back to a running backend `GET /api/openapi.json` URL if `OPENAPI_SPEC_PATH` is overridden).
4. Both repositories maintain clean Git histories (`git status --short` empty at the end of every execution turn).

---

## 3. Rust Backend Toolchain & Crate Stack

- **Rust Toolchain:** Stable `1.99+`, Edition `2024`.
- **TLS Rule:** All HTTP/S3 TLS stacks MUST use **`rustls`** (`rustls-tls` / `aws-smithy-http-client` default rustls or `reqwest` with `rustls-tls`) so the slim Debian runtime container requires no runtime `libssl` coupling.

### Core `Cargo.toml` Dependencies

| Category | Crate | Role |
| :--- | :--- | :--- |
| Async Runtime & HTTP | `tokio` (`full`), `axum` (`0.8+`), `axum-extra` (`typed-header`), `tower`, `tower-http` (`cors`, `trace`, `request-id`, `fs`) | Async server, Range headers, structured HTTP middleware |
| OpenAPI 3.1 | `utoipa` (`axum_extras`, `chrono`, `uuid`), `utoipa-axum` | Compile-time OpenAPI 3.1 schema generation & router binding |
| S3 SDK & TLS | `aws-config`, `aws-sdk-s3`, `aws-credential-types`, `aws-smithy-types`, `aws-smithy-http-client` (with custom TLS CA/insecure connector via `rustls` / `hyper-rustls`), `http-body-util` | Full S3-compatible operations, path-style, checksum config, STS, anonymous, presigning |
| CLI & Config | `clap` (`4`, `derive`, `env`), `dotenvy`, `toml`, `serde`, `serde_json` | 5-tier config precedence & atomic TOML persistence |
| Caching & Concurrency | `moka` (`future`), `dashmap`, `bytes`, `futures` | Prefix index cache, permission cache, L1 thumbnail cache, single-flight coalescing, stream ring buffer |
| Media & EXIF | `image` (`0.25+`, `jpeg`, `png`, `webp`, `gif`, `avif`, `bmp`, `tiff`), `fast_image_resize` (`image`), `kamadak-exif` | SIMD thumbnail resizing, EXIF orientation baking, EXIF extraction, WebP encoding |
| Utilities & Observability | `tracing`, `tracing-subscriber` (`env-filter`, `json`), `thiserror`, `uuid` (`v4`), `chrono` (`serde`), `sha2`, `hex`, `http-range-header`, `percent-encoding`, `globset`, `rust-s3`? (no, use `aws-sdk-s3` exclusively), `reqwest` (`rustls-tls`, `stream` optional for loopback tests) | Error mapping, hashing cache keys, Range parsing, IAM wildcard matching |
| Testing (`dev-dependencies`) | `tempfile`, `wiremock` or `axum` mock S3 / `tower::ServiceExt` (`oneshot`), `serial_test` | Isolated config, precedence, mock S3, and real MinIO integration tests |

---

## 4. Frontend LTS Toolchain (`../rust-s3-navigator-ui`)

- **Runtime & Package Manager:** Node `22 LTS`, `pnpm` (`10+` / `11+`).
- **Application Stack:**
  - `react` (`^19.x`) & `react-dom` (`^19.x`)
  - `vite` (`^6.x`) & `@vitejs/plugin-react`
  - `typescript` (`^5.7+`, `"strict": true`)
  - `tailwindcss` (`^4.x`, `@tailwindcss/vite`)
  - `@tanstack/react-query` (`^5.x`)
  - `hls.js` (`^1.5+` / latest stable `1.x`)
  - `lucide-react` (clean icon system)
  - `openapi-fetch` + `openapi-typescript` (dev)
- **Test & Lint Stack:**
  - `vitest`, `@testing-library/react`, `@testing-library/user-event`, `jsdom`
  - `@playwright/test`
  - `eslint`, `typescript-eslint`, `eslint-plugin-react-hooks`

---

## 5. Container Runtime Architecture (Decision 5.4)

### 5.1 Backend `Dockerfile` (Multi-Stage + Media Runtime)

1. **Stage 1 (`builder`):** `rust:1-bookworm`
   - Caches dependency compilation cleanly (`Cargo.toml` + `Cargo.lock` pre-build layer, then `src/`).
   - Builds `cargo build --release --bin s3-navigator`.
2. **Stage 2 (`runtime`):** `debian:bookworm-slim`
   - Installs runtime packages cleanly with `--no-install-recommends`:
     - `ffmpeg` (ships both `ffmpeg` and `ffprobe` binaries + codecs)
     - `ca-certificates`
     - `tzdata`
     - `curl` (optional lightweight container healthcheck or minimal Rust subcommand `--healthcheck`) — *Preferred:* ship a tiny `--healthcheck` flag or `curl` so `HEALTHCHECK` works with zero external bloat. Wait: let's add `s3-navigator --healthcheck` OR install `wget`/`curl`. Actually installing `curl` adds ~4 MB or `--healthcheck` adds 0 MB! Let's specify `curl` or `--healthcheck` (`s3-navigator --healthcheck` is deterministic and requires zero extra packages, or `curl` for `docker compose` compatibility; let's support `--healthcheck` CLI flag in `s3-navigator` so `HEALTHCHECK CMD ["/usr/local/bin/s3-navigator", "--healthcheck"]` works cleanly with zero extra OS packages!).
   - Creates non-root system user `s3nav` (`UID 10001`, `GID 10001`).
   - Creates `/config` and `/cache` owned by `10001:10001`.
   - Sets default environment:
     - `S3NAV_CONFIG_PATH=/config/config.toml`
     - `S3NAV_CACHE_DIR=/cache`
     - `S3NAV_LISTEN_ADDR=0.0.0.0:8080`
     - `S3NAV_LOG_FORMAT=json`
   - Exposes `8080`, declares `VOLUME ["/config", "/cache"]`, runs as `USER 10001:10001`.

### 5.2 UI `Dockerfile` & `nginx.conf` (`../rust-s3-navigator-ui`)

1. **Stage 1 (`builder`):** `node:22-bookworm-slim`
   - Enables `corepack` / `pnpm`, installs frozen lockfile (`pnpm install --frozen-lockfile`), builds static SPA (`pnpm run build`).
2. **Stage 2 (`runtime`):** `nginx:1.27-alpine`
   - Serves `/usr/share/nginx/html` with SPA fallback (`try_files $uri $uri/ /index.html`).
   - Proxies `/api/`, `/healthz`, and `/readyz` to `http://${BACKEND_HOST:-backend}:${BACKEND_PORT:-8080}` (via Nginx `envsubst` template `/etc/nginx/templates/default.conf.template`).
   - **Streaming & Large Upload Directives (Critical):**
     - `proxy_buffering off;`
     - `proxy_request_buffering off;`
     - `client_max_body_size 0;` (allows multi-GB streaming uploads and multipart chunks without Nginx temp-file bottlenecks)
     - `proxy_http_version 1.1;`
     - `proxy_read_timeout 3600s;` and `proxy_send_timeout 3600s;`
     - Preserves `Range`, `If-Range`, `If-None-Match`, `Content-Range`, `Accept-Ranges` headers verbatim.

### 5.3 `docker-compose.yml`

Defines three coordinated services:
1. **`backend`:** Builds `.` (`Dockerfile`), mounts named/host volumes for `/config` and `/cache`, exposes `8080:8080` (configurable), passes optional `.env`, healthchecked on `/healthz`.
2. **`ui`:** Builds `../rust-s3-navigator-ui` (`Dockerfile`), exposes `3000:80` (or `${UI_PORT:-3000}:80`), depends on `backend` (`service_healthy`).
3. **`minio` & `minio-init` (profile: `dev`):** Runs `minio/minio` on ports `9000` (S3 API) and `9001` (MinIO Console) with deterministic dev credentials (`minioadmin` / `minioadmin123`) and `minio-init` creating test buckets + sample policies (`readwrite`, `readonly`, `prefix-scoped`) for local development and integration testing.

---

## 6. CLI Subcommands & Utility Modes

The `s3-navigator` binary supports fast-path utility modes prior to server binding:
- `--export-openapi <PATH>`: Exports the compiled OpenAPI 3.1 JSON document to `<PATH>` and exits `0` without requiring `config.toml` or S3 connectivity.
- `--validate-config`: Runs the full 5-tier config loader & validation pipeline and exits `0` (printing redacted effective config summary) or non-zero on validation error.
- `--healthcheck`: Performs an HTTP GET against `http://127.0.0.1:<listen_port>/healthz` (derived from `S3NAV_LISTEN_ADDR` / `--listen-addr`) and exits `0` on HTTP `200`, `1` otherwise.

---

## 7. Use-Case Test Plan

1. **`test_openapi_export_contract`:** Executes OpenAPI export cleanly into a temp file, parses as JSON, validates `openapi` starts with `3.1.`, verifies `/healthz`, `/readyz`, `/api/v1/profiles`, `/api/v1/profiles/{profile_id}/buckets/{bucket}/objects`, `/media/thumbnail`, and `/video/stream` paths exist, and verifies it matches committed `openapi/openapi.json` (drift check).
2. **`test_system_capabilities_and_health`:** Boots router in memory, asserts `/healthz` returns `200 OK` immediately and `/readyz` checks `ffmpeg`/`ffprobe` availability and reports `ready` vs `degraded` accurately when `ffmpeg_path` points to a nonexistent binary.
3. **`test_container_build_smoke` (CI / optional local Docker check):** Builds backend image and verifies `ffmpeg -version`, `ffprobe -version`, non-root `id -u == 10001`, and `s3-navigator --validate-config` inside the container.
