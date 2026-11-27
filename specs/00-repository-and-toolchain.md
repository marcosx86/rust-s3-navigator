# `specs/00-repository-and-toolchain.md` — Repository Topology, Rust Toolchain, Container Runtime & CI

> **Status:** Implemented. Sibling Web UI toolchain, Nginx container, and UI CI live in [`../../rust-s3-navigator-ui/specs/00-ui-toolchain-and-container.md`](../../rust-s3-navigator-ui/specs/00-ui-toolchain-and-container.md).

## 1. Purpose & Owned Files

Defines the dual sibling repository coordination boundary, Rust crate baseline (`Cargo.toml`), multi-stage backend runtime image (`Dockerfile`), `docker-compose.yml` orchestration, GitHub Actions CI, CLI utility modes, and OpenAPI 3.1 export contract for `rust-s3-navigator`.

### Owned Files
- `.gitignore`, `.dockerignore`
- `Cargo.toml`, `Cargo.lock`
- `Dockerfile`, `docker-compose.yml`
- `.github/workflows/ci.yml`
- `openapi/openapi.json`
- `tests/common/mod.rs`, `tests/test_toolchain_openapi.rs`

---

## 2. Dual Sibling Repository Coordination

```text
workspace/
├── rust-s3-navigator/      # Backend crate, specs/00..05, openapi/openapi.json, Compose
└── rust-s3-navigator-ui/   # Sibling UI crate/app, UI specs/00..02, Vitest + Playwright, Nginx image
```

1. `rust-s3-navigator` owns the Rust backend specifications (`SPEC.md`, `specs/00`–`05`) and exports the canonical OpenAPI 3.1 contract ([`openapi/openapi.json`](../openapi/openapi.json)).
2. Whenever backend API DTOs or routes change, `cargo run -- --export-openapi openapi/openapi.json` MUST run before committing, checked by `test_openapi_export_contract`.
3. `../rust-s3-navigator-ui` owns its frontend specifications (`SPEC.md`, `specs/00`–`02`) and regenerates typed TypeScript bindings (`src/api/schema.d.ts`) from `../rust-s3-navigator/openapi/openapi.json` via `pnpm run gen:api`.

---

## 3. Rust Backend Toolchain & Crate Stack (`Cargo.toml`)

- **Rust Baseline:** Stable `1.94+`, Edition `2024`.
- **TLS Rule:** All HTTP/S3 stacks compile with **`rustls`** (`hyper-rustls` + `rustls` with `ring` crypto provider and `webpki-tokio`) so `debian:bookworm-slim` needs no runtime `libssl` coupling.

### Core Dependencies

| Category | Crates | Role |
| :--- | :--- | :--- |
| Async Runtime & HTTP | `tokio` (`full`), `axum` (`0.8`), `tower` (`0.5`), `tower-http` (`0.6`, `cors`, `trace`, `request-id`), `http`, `http-body`, `http-body-util`, `tokio-util` (`io`) | Async HTTP server, CORS/tracing middleware, streaming bodies |
| OpenAPI 3.1 | `utoipa` (`6.0`, `axum_extras`, `chrono`, `uuid`), `utoipa-axum` (`0.3`) | Compile-time OpenAPI 3.1 schema generation & Axum route registration |
| S3 SDK & TLS | `aws-config` (`1.13`), `aws-sdk-s3` (`1.162`), `aws-credential-types`, `aws-smithy-http-client` (`rustls-ring`), `aws-smithy-runtime-api`, `aws-smithy-types`, `hyper` (`1`), `hyper-util`, `hyper-rustls` (`0.27`), `rustls` (`0.23`), `rustls-pemfile` | Full S3-compatible operations, path-style, checksum modes, STS tokens, anonymous access, presigning, custom CA/TLS connector |
| CLI & Config | `clap` (`4`, `derive`), `dotenvy` (`0.15`), `toml` (`0.8`), `serde` (`derive`), `serde_json` | Strict 5-tier config precedence & atomic TOML persistence |
| Caching & Concurrency | `moka` (`0.12`, `future`), `dashmap` (`6`), `bytes`, `futures-core` | Bounded prefix index, permission cache, L1/L2 caches, single-flight coalescing |
| Media & EXIF | `image` (`0.25`, `jpeg`/`png`/`webp`/`gif`/`bmp`/`tiff`), `fast_image_resize` (`6`, `image`), `kamadak-exif` (`0.6`) | SIMD thumbnail resizing, EXIF orientation baking, metadata extraction, WebP encoding |
| Utilities & Observability | `tracing`, `tracing-subscriber` (`env-filter`, `json`, `fmt`), `thiserror` (`2`), `uuid` (`v4`), `chrono`, `url`, `percent-encoding`, `http-range-header`, `sha2`, `hex` | Structured error envelopes, SHA-256 cache keys, Range parsing, redaction logging |
| Dev / Test | `tempfile` (`3`), `serial_test` (`3`) + embedded Axum mock S3 (`tests/common/mod.rs`) | Isolated config/env tests, stateful S3 simulation, mock/MinIO integration |

---

## 4. Container Runtime (`Dockerfile`), Compose & CI

### 4.1 Backend `Dockerfile`
1. **Stage 1 (`builder`):** `rust:1-bookworm` — caches dependencies via stubbed `Cargo.toml` + `Cargo.lock` build layer, then compiles and strips `target/release/s3-navigator`.
2. **Stage 2 (`runtime`):** `debian:bookworm-slim`
   - Installs `--no-install-recommends`: `ffmpeg` (ships `ffmpeg` + `ffprobe`), `ca-certificates`, `tzdata`.
   - Creates non-root system user/group `s3nav` (`UID 10001`, `GID 10001`) owning `/config` and `/cache`.
   - Sets defaults: `S3NAV_CONFIG_PATH=/config/config.toml`, `S3NAV_CACHE_DIR=/cache`, `S3NAV_LISTEN_ADDR=0.0.0.0:8080`, `S3NAV_LOG_FORMAT=json`.
   - Exposes port `8080`, declares `VOLUME ["/config", "/cache"]`, runs as `USER 10001:10001`, and uses built-in `HEALTHCHECK CMD ["/usr/local/bin/s3-navigator", "--healthcheck"]` (zero external `curl`/`wget` bloat).

### 4.2 `docker-compose.yml`
Coordinates `backend` (named volumes `s3nav_config:/config`, `s3nav_cache:/cache`, port `8080`), sibling `ui` (context `../rust-s3-navigator-ui`, port `3000`, `depends_on: backend: service_healthy`), and opt-in `minio` + `minio-init` under `profiles: ["dev", "test"]` seeding `media-test`, `readonly-test`, and `public-test` with `minioadmin` / `minioadmin123`.

### 4.3 GitHub Actions Workflow (`.github/workflows/ci.yml`)
- **`check`:** Installs `ffmpeg`, runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
- **`audit`:** Installs and runs `cargo audit`.
- **`docker` (`needs: [check, audit]`):** Multi-platform (`linux/amd64`, `linux/arm64`) Buildx push to `ghcr.io/${{ github.repository }}` tagged with `latest` (default branch), branch ref, and `sha-*`, running uncached daily at `03:00 UTC` for security updates.

---

## 5. CLI Utility Modes

Implemented prior to Axum server binding in `src/main.rs`:
- `--export-openapi <PATH>`: Writes OpenAPI 3.1 JSON to `<PATH>` and exits `0` without requiring config files or S3 access.
- `--validate-config`: Resolves all 5 configuration tiers, prints a secret-redacted summary, and exits `0` (or code `2` on invalid config).
- `--healthcheck`: Probes `GET http://127.0.0.1:<listen_port>/healthz` and exits `0` on HTTP `200`, non-zero otherwise.

---

## 6. Test Coverage (`tests/test_toolchain_openapi.rs`)

1. **`test_openapi_export_contract`:** Validates `openapi` version starts with `3.1.`, asserts all canonical health, system, profile, permission, object, media, and video/HLS endpoints exist, and fails if exported output drifts from committed `openapi/openapi.json`.
2. **`test_system_capabilities_and_health`:** Verifies `GET /healthz` (`200 OK`), `GET /readyz` (`ready` with `ffmpeg`/`ffprobe`/`cache_dir_writable`, and `503 degraded` when `ffmpeg_path` is missing), and `GET /api/v1/system/capabilities`.
3. **`test_cli_utility_modes`:** Invokes compiled `s3-navigator` for `--export-openapi`, `--validate-config` secret redaction (`AKIA••••DEMO`), and malformed TOML fail-fast exit code `2`.
