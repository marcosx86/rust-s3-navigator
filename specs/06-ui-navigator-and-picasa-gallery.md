# `specs/06-ui-navigator-and-picasa-gallery.md` — Web UI Navigator, Profiles, Permissions & Picasa Gallery

## 1. Purpose & Owned Files

Specifies the sibling Web UI (`/home/marcos/git/rust-s3-navigator-ui`) built on the LTS React 19 + Vite + TypeScript + Tailwind v4 + TanStack Query v5 stack: typed OpenAPI client generation, persistent S3 connection management, bucket/prefix workspace, permissions inspector, classic Google Picasa numbered pagination & zoom slider, lightbox gallery with filmstrip, and permission-gated object management workflows.

### Owned Files (`../rust-s3-navigator-ui`)
- `src/api/schema.d.ts`, `src/api/client.ts`, `src/api/errors.ts`
- `src/components/*` (shared UI primitives, theme toggle, toast/modal framework)
- `src/features/profiles/*` (Profile switcher, Full S3 Connection Form, Override Badges)
- `src/features/permissions/*` (Capability Badge, Permissions Inspector Drawer, Policy/ACL Modal)
- `src/features/browser/*` (Sidebar Bucket/Prefix Tree, Breadcrumbs, Toolbar, Detail List View, Object Actions & Batch Bar)
- `src/features/gallery/*` (Picasa Grid, Continuous Zoom Slider, Picasa Pagination Bar, Folder 2x2 Collage Card, Lightbox + Filmstrip + EXIF/Metadata Panel)
- `src/features/uploads/*` (Drag & Drop Upload Manager, Multipart Progress Queue)
- `tests/*` (Vitest unit & component suites), `e2e/*` (Playwright browser suites)

---

## 2. Typed OpenAPI Client & Global State

1. `pnpm run gen:api` executes `openapi-typescript ../rust-s3-navigator/openapi/openapi.json -o src/api/schema.d.ts`.
2. `src/api/client.ts` wraps `openapi-fetch`, parses the backend `ErrorEnvelope` (`specs/01`), and attaches a global response interceptor:
   - Whenever any response returns `403 S3_ACCESS_DENIED`, automatically invalidates TanStack Query `["permissions", profileId, bucket]` queries and displays an actionable permission toast citing `error.message` and `error.action`.
3. URL search parameters (`profile`, `bucket`, `prefix`, `page`, `per_page`, `sort`, `order`, `search`, `media_type`, `view`, `item`) remain bidirectionally synchronized with React state so browser Back/Forward, deep-linking, and refreshes preserve exact Picasa pagination and lightbox state.

---

## 3. Visual Design & Ergonomics

- **Aesthetic:** Clean, responsive studio explorer with curated **Light** and **Dark** themes (persisted in `localStorage`, defaulting to OS preference), crisp geometric/sans typography, subtle hairline borders, high-contrast focus rings, and zero bloated visual clutter.
- **Responsive Layout:**
  - **Left Sidebar (collapsible):** Active Profile selector + "Manage Profiles", Buckets list (with **Direct Bucket Name input fallback** when `list_buckets` is denied), active prefix quick tree, and **Permissions Summary Pill**.
  - **Top Workspace Header:** Path breadcrumbs (click any segment to jump), global search input, Media Type filter pills (`All`, `Photos`, `Videos`, `Audio`, `Files`), Sort control (`Name`, `Date`, `Size`, `Type` + direction), View Mode switch (`Gallery` / `List`), and Refresh button.
  - **Contextual Action Bar:** `Upload`, `New Folder`, and multi-select batch toolbar (`Download`, `Move`, `Copy`, `Delete`).

---

## 4. Persistent S3 Connection & Profile Form (Decision 5.5)

1. **Profile Drawer / Settings Modal:**
   - Displays all profiles from `GET /api/v1/profiles`, highlighting the default profile, connection status, and **Precedence Override Badges** (`CLI`, `ENV`, `.env`, `Config File`). When a field is shadowed by CLI/env (`overridden_fields`), shows a clear inline badge + tooltip explaining the runtime override won't be overwritten on disk.
2. **Full S3-Compatible Form Sections:**
   - **Core Connection:** Profile Name, Endpoint URL (presets helper: AWS S3, MinIO, Cloudflare R2, Custom), Region, Access Mode (`Credentials` vs `Anonymous Public Bucket`), Access Key ID, Secret Access Key (write-only password input; when editing an existing profile, shows placeholder `"•••••••• (unchanged — leave blank to keep)"`), Session Token (optional STS).
   - **S3 Compatibility & Network (Collapsible Advanced):** `Force Path-Style`, `Request Checksum Calculation` (`when_required` / `when_supported`), `Response Checksum Validation` (`when_required` / `when_supported`), `Custom CA Bundle Path`, `Allow Insecure TLS (Self-Signed)` (with warning banner), `Root Prefix Jail`, `Default Bucket`, `Connect Timeout (s)`, `Read Timeout (s)`, `Max Retries`, `Presign TTL (s)`.
3. **Actions:**
   - **Test Connection:** Calls `POST /api/v1/profiles/test-adhoc` (passing `reuse_secret_from_profile_id` when editing without retyping secret) and displays exact latency, resolved endpoint, TLS status, and bucket-list/head probe result BEFORE saving.
   - **Save Profile:** Persists atomically to backend `config.toml` (`POST` or `PUT`), selects profile, and refreshes bucket list.

---

## 5. Permissions Inspector & Full Gating UI (Decision 5.3)

1. **Inline Gating:** Every control (`Upload`, `New Folder`, `Rename/Move`, `Copy`, `Delete`, `Edit Tags`, `Presign URL`, `Download`) reads `effective_permissions` from the active listing response:
   - `allowed`: normal interactive control.
   - `unknown`: interactive (e.g., write buttons before running write probe), passively learns if S3 returns `403`.
   - `denied`: button disabled (`aria-disabled="true"`) with tooltip showing exact `reason` and `source` (`policy` / `acl` / `probe` / `observed_error`).
2. **Permissions Inspector Drawer:**
   - Displays grouped capability chips (`Service`, `Bucket`, `Read`, `Write & Mutate`) with color-coded status, provenance tag, and exact reason.
   - **"Test Write Permissions" button:** Triggers opt-in `POST .../permissions/probe` (`include_write_probe: true`) with clear note that it runs an immediately aborted multipart probe leaving zero objects.
   - **Raw Bucket Policy & ACL Tabs:** Renders formatted read-only IAM JSON (`GetBucketPolicy`) and parsed ACL grants (`GetBucketAcl`) when permitted.

---

## 6. Classic Google Picasa Gallery, Pagination & Lightbox

1. **Google Picasa Pagination Bar (Top/Bottom):**
   - Renders `« Prev | 1 2 3 … 12 13 14 | Next »` numbered page buttons using the backend's pagination window.
   - Shows `"Showing 49–96 of 1,420 items"` (or `"Showing 49–96 of 50,000+ (bookmarked)"` in Mode B).
   - Includes **Items Per Page** selector (`24`, `48`, `96`, `192`) and **Jump to Page** numeric input.
2. **Signature Picasa Thumbnail Size Slider:**
   - Continuous slider in the bottom/gallery status bar (`120px` to `360px` card width) smoothly resizing CSS grid columns in real time.
   - Automatically selects optimal backend thumbnail bucket: `<= 190px -> sm`, `191..=310px -> md`, `> 310px -> lg` with IntersectionObserver lazy loading + smooth fade-in.
3. **Album / Folder & Media Cards:**
   - **Folder Cards:** Render a 2x2 photo/video mosaic via `/media/folder-cover` (when child media exists) overlaid cleanly with folder title, evoking classic Picasa albums.
   - **Media Cards:** Preserve crisp thumbnail framing, display media type badge (`VIDEO` + duration or `IMAGE`), selection checkbox on hover/select-mode, and quick action menu (`Preview`, `Download`, `Tags`, `Rename/Move`, `Copy`, `Presign`, `Delete`).
4. **Gallery Lightbox + Classic Bottom Filmstrip:**
   - Opens on media card click (synced to `?item=<key>` URL param).
   - **For Images:** High-res `/media/preview` with mouse-wheel / `+`/`-` zoom, drag-to-pan, fit-to-screen (`0`), and rotation indicator.
   - **For Videos:** Embeds the **YouTube-Grade Video Player (`specs/07`)** cleanly inside the stage!
   - **For Audio:** Waveform/cover card + native HTML5 `<audio>` controls + metadata.
   - **Bottom Filmstrip Tray:** Horizontally scrollable row of `sm` thumbnails for the active gallery page (auto-centering current item) with Next/Prev keyboard navigation (`←`/`→`), `Esc` to close, and `I` to toggle the **Inspector Side Panel** (EXIF camera specs, S3 headers/ETag, editable Tags, Presign URL generator, and Permissions summary).

---

## 7. Permission-Gated Write & Object Workflows

1. **Multi-File Drag & Drop Upload Manager:**
   - Dragging files over the browser grid highlights the dropzone targeting the current `prefix` (when `write_object != denied`).
   - Floating bottom-right upload queue shows per-file progress, speed, and cancel/retry:
     - Files `<= 16 MiB`: single streaming `PUT .../object`.
     - Files `> 16 MiB`: automatic chunked multipart upload (`8 MiB` parts, concurrent queue of 3 parts, clean abort on cancel).
2. **Object Actions:**
   - **New Folder**, **Rename / Move** (destination prefix/key picker), **Copy** (with overwrite toggle), **Single & Batch Delete** (lists selected count, requires explicit prefix confirmation for recursive prefix deletion), **Tag Editor** (key/value pairs up to 10 tags), and **Presigned URL Generator** (`GET` or `PUT`, expiry dropdown, one-click copy).

---

## 8. Use-Case Test Plan

1. **Vitest — `picasa-pagination.test.tsx`:** Verifies numbered page buttons, ellipsis placement, `per_page` change resets to page 1, URL query param sync, and bookmarked mode `"50,000+"` indicator.
2. **Vitest — `zoom-slider.test.tsx`:** Verifies slider bounds (`120..360`) map accurately to `sm`/`md`/`lg` thumbnail URLs without re-fetching unnecessarily on tiny drags.
3. **Vitest — `permissions-gating.test.tsx`:** Renders toolbar & context menu under `read-only` vs `read-write` vs `list-only` capability fixtures; asserts forbidden actions are disabled with exact `reason` tooltips and `403` errors trigger permission invalidation.
4. **Vitest — `profile-form.test.tsx`:** Verifies CLI/Env override badges render accurately, `PUT` payload omits `secret_access_key` when left blank, and `test-adhoc` runs before saving.
5. **Playwright E2E — `navigator-gallery.spec.ts`:** Connects against running backend + MinIO test bucket, navigates folders, switches List/Gallery views, adjusts Picasa zoom slider, pages across items, opens Lightbox + Filmstrip, checks EXIF/metadata panel, and tests permission-gated upload -> rename -> tag -> delete flow.
