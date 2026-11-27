# Repository Agent Directives (`rust-s3-navigator`)

## 1. MANDATORY: Spec-Driven Development (`SPEC.md` -> `specs/` -> Implementation)

**Hard Directive:** This repository follows strict spec-driven development. All feature specifications live in `specs/*.md` and originate from the foundational architecture in `SPEC.md`. Project-specific technical mappings — including the **Spec-to-Code Map**, **Architectural Non-Negotiables**, and **Toolchain & Execution Conventions** — live in `SPEC.md` rather than this directives file.

### Workflow Rules

1. **Source of Truth:**
   - Treat `SPEC.md` and `specs/*.md` as the canonical specification for architecture, repository topology, API/data contracts, configuration, toolchain conventions, non-negotiables, and observable behavior.
2. **Discuss & Confirm Before Editing:**
   - Any proposed modification to behavior, architecture, schemas, API contracts, configuration, or repository structure **MUST** first be discussed with concrete suggestions and explicitly confirmed by the user before modifying `SPEC.md` or `specs/*.md`.
3. **Propagate in Strict Order (`SPEC.md` / `specs/` -> Project):**
   - Once confirmed, **first** integrate the change into `SPEC.md` and the affected `specs/*.md` files (and `.env.example` or configuration templates when environment variables change), and **then** replicate those specifications into the codebase and tests.
   - Do not implement un-specced behavior ahead of `specs/*.md`.

---

## 2. MANDATORY: Use-Case Driven Test Coverage

**Hard Directive:** Every feature and modification must have automated test coverage modeled around concrete use cases aligned with the `rust-s3-navigator` goals defined in `SPEC.md` and `specs/*.md`.

### Testing Rules

1. **Cover Real Project Use Cases:**
   - Add or update unit and integration tests (backend and frontend, as mapped in `SPEC.md`) to exercise end-to-end project scenarios, including:
     - S3-compatible connection configuration, credential/profile handling, endpoint/path-style/region/TLS parameters, and permission evaluation across bucket, prefix, and object operations.
     - Folder/prefix navigation, object listing, sorting, filtering, and Google Picasa-style pagination contracts.
     - Media gallery inspection, thumbnail generation/caching/delivery, and content-type safety.
     - Video playback backend contracts (HTTP `Range` streaming, seeking/buffering optimization, stream/track inspection and selection, and browser-native compatibility) as well as frontend player behavior (buffering, stats, advanced speed, loop, and stream controls).
     - Health endpoints, structured logging, error contracts, and security boundaries (no credential leakage, path/key traversal protection, SSRF prevention).
2. **Verify Before Committing:**
   - Run and pass the relevant test suites defined in `SPEC.md` (**Toolchain & Execution Conventions**) before concluding any code or behavior change.

---

## 3. MANDATORY: Git Commit at End of Every Prompt Execution

**Hard Directive:** Whenever a prompt execution creates, modifies, or deletes any file in this repository (or in the sibling UI repository `../rust-s3-navigator-ui`), you **MUST** stage those changes and create a descriptive git commit **before finishing your final response**.

### Commit Rules & Hygiene

1. **One Logical Commit Per Prompt Round:**
   - Do not leave uncommitted changes in the working tree at the end of a prompt execution.
   - Stage only the files intended for the repository (`git add ...`) and verify nothing stray remains (`git status --short` must be clean before concluding).
   - When changes span both this repository and the sibling UI repository (`../rust-s3-navigator-ui`), commit changes in each affected repository with clean `git status --short` in both.
2. **Conventional Commits Format:**
   - Use Conventional Commits headers:
     - `feat(<scope>): ...` — new features or capabilities
     - `fix(<scope>): ...` — bug fixes
     - `docs(<scope>): ...` — documentation or `specs/` updates
     - `refactor(<scope>): ...` — non-behavioral restructuring
     - `test(<scope>): ...` — tests and fixtures
     - `chore(<scope>): ...` — build/tooling/maintenance updates
   - Common scopes in this repository: `s3`, `permissions`, `api`, `media`, `thumbnails`, `streaming`, `ui`, `player`, `config`, `telemetry`, `specs`, `agent`, `ci`.
3. **Never Commit Secrets or Generated Artifacts:**
   - Never commit `.env`, `config.toml` (only `.env.example` and `config.example.toml` are committed), `*.local.toml`, S3 credentials, access/secret keys, session tokens, or TLS private keys.
   - Never commit build outputs, caches, or dependency trees (`target/`, `node_modules/`, `dist/`, `.cache/`, thumbnail/media caches, or temporary test fixtures generated at runtime).
4. **Keep `specs/` in Sync:**
   - Include updated `SPEC.md`, `specs/*.md`, `.env.example`, `config.example.toml`, code, and use-case tests together cleanly within their logical commit(s).

---

## 4. Two-Phase Turn Protocol (Bridging Directives #1 & #3)

1. **Turn Phase A — Proposal / Discussion (Read-Only):**
   - When a user prompt proposes a new feature, architectural choice, or behavior change not yet confirmed in `specs/`, **do not modify any repository files**.
   - Inspect the codebase, research trade-offs as needed, present concrete `SPEC.md` / `specs/*.md` suggestions and use-case test plans, and wait for explicit user confirmation. Because the working tree remains untouched, no git commit is created in Phase A.
2. **Turn Phase B — Confirmed Execution:**
   - Once confirmed, execute strictly in order: update `SPEC.md` + affected `specs/*.md` (and `.env.example` if needed) -> implement changes in backend/frontend code + use-case tests -> run the test suites defined in `SPEC.md` -> stage and create the git commit(s) -> verify `git status --short` is clean before replying.
