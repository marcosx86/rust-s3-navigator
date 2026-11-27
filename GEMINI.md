# Repository Agent Directives (`rust-s3-navigator`)

## 1. MANDATORY: Spec-Driven Development (`SPEC.md` -> `specs/` -> Implementation)

**Hard Directive:** This repository follows strict spec-driven development. Backend feature specifications live in `specs/00`–`05` and originate from [`SPEC.md`](SPEC.md). Frontend UI specifications live in the sibling repository [`../rust-s3-navigator-ui/SPEC.md`](../rust-s3-navigator-ui/SPEC.md) (`../rust-s3-navigator-ui/specs/`).

### Workflow Rules

1. **Source of Truth:**
   - Treat `SPEC.md`, `specs/00`–`05`, and [`openapi/openapi.json`](openapi/openapi.json) as the canonical specification for backend architecture, API/data contracts, configuration, toolchain conventions, non-negotiables, and observable behavior.
2. **Discuss & Confirm Before Editing:**
   - Any proposed modification to behavior, architecture, schemas, API contracts, configuration, or repository structure **MUST** first be discussed with concrete suggestions and explicitly confirmed by the user before modifying `SPEC.md` or `specs/*.md`.
3. **Propagate in Strict Order (`SPEC.md` / `specs/` -> Project):**
   - Once confirmed, **first** integrate the change into `SPEC.md` and the affected `specs/*.md` files (and `.env.example` or `config.example.toml` when configuration changes), **then** replicate those specifications into the codebase and tests, and re-export `openapi/openapi.json` when API schemas or routes change.
   - Do not implement un-specced behavior ahead of `specs/*.md`.

---

## 2. MANDATORY: Use-Case Driven Test Coverage

**Hard Directive:** Every feature and modification must have automated test coverage modeled around concrete use cases aligned with [`SPEC.md`](SPEC.md) and `specs/00`–`05`.

### Testing Rules

1. **Cover Real Project Use Cases:**
   - Add or update integration and unit tests covering:
     - S3 connection configuration, 5-tier precedence, credential/profile handling, endpoint/path-style/region/TLS parameters, and permission evaluation across bucket, prefix, and object operations.
     - Folder/prefix navigation, object listing, sorting, filtering, Google Picasa-style pagination, and object/multipart/tag/presign operations.
     - Media gallery inspection, WebP thumbnail generation/caching/delivery, EXIF extraction, folder covers, storyboards, and content-type safety.
     - Video streaming contracts (HTTP `Range` read-ahead streaming, loopback proxy, `ffprobe` tracks/sidecars, WebVTT subtitles, and CMAF HLS remuxing).
     - Health endpoints, structured logging, error contracts, and security boundaries (no credential leakage, path/key traversal protection, SSRF prevention).
2. **Verify Before Committing:**
   - Run and pass the backend verification commands (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`) defined in `SPEC.md` before concluding any code or behavior change.

---

## 3. MANDATORY: Git Commit at End of Every Prompt Execution

**Hard Directive:** Whenever a prompt execution creates, modifies, or deletes any file in this repository (or in the sibling UI repository `../rust-s3-navigator-ui`), you **MUST** stage those changes and create a descriptive git commit **before finishing your final response**.

### Commit Rules & Hygiene

1. **One Logical Commit Per Prompt Round:**
   - Do not leave uncommitted changes in the working tree at the end of a prompt execution.
   - Stage only the files intended for the repository (`git add ...`) and verify `git status --short` is clean in both `rust-s3-navigator` and `../rust-s3-navigator-ui` when edits span both repositories.
2. **Conventional Commits Format:**
   - `feat(<scope>): ...`, `fix(<scope>): ...`, `docs(<scope>): ...`, `refactor(<scope>): ...`, `test(<scope>): ...`, `chore(<scope>): ...`.
   - Common backend scopes: `s3`, `permissions`, `api`, `media`, `thumbnails`, `streaming`, `config`, `telemetry`, `specs`, `agent`, `ci`.
3. **Never Commit Secrets or Generated Artifacts:**
   - Never commit `.env`, `config.toml` (only `.env.example` and `config.example.toml` are committed), `*.local.toml`, S3 credentials, access/secret keys, session tokens, or TLS private keys.
   - Never commit `target/` or runtime cache directories (`.cache/`).
4. **Keep `specs/` & OpenAPI in Sync:**
   - Include updated `SPEC.md`, `specs/*.md`, `openapi/openapi.json`, `.env.example`, `config.example.toml`, code, and tests cleanly within their logical commit(s).

---

## 4. Two-Phase Turn Protocol (Bridging Directives #1 & #3)

1. **Turn Phase A — Proposal / Discussion (Read-Only):**
   - When proposing unconfirmed changes to specs, architecture, or behavior, inspect without modifying repository files, present concrete options/test plans, and wait for user confirmation.
2. **Turn Phase B — Confirmed Execution:**
   - Execute strictly in order: update `SPEC.md` + affected `specs/*.md` (and `.env.example`/`config.example.toml` if needed) -> implement backend code + tests -> export `openapi/openapi.json` if API changed -> run verification commands -> commit cleanly -> confirm `git status --short` is clean.
