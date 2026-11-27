# `specs/04-media-gallery-and-thumbnails.md` — Media Inspection, EXIF, Thumbnails, Storyboards & Caching

## 1. Purpose & Owned Files

Handles media classification, EXIF extraction and orientation normalization, SIMD-accelerated WebP thumbnail generation, loopback Range-proxied FFmpeg video poster and storyboard sprite extraction, classic Picasa folder 2x2 collage covers, inline preview streaming, and a 2-tier ETag-keyed cache with single-flight coalescing.

### Owned Files
- `src/media/mod.rs`
- `src/media/classify.rs`
- `src/media/exif.rs`
- `src/media/image_thumb.rs`
- `src/media/range_proxy.rs`
- `src/media/video_thumb.rs`
- `src/media/cache.rs`
- `src/media/routes.rs`
- `tests/test_media_thumbnails.rs`

---

## 2. Media Classification & Safety

1. **Extension + Content-Type + Sniffing:**
   - **Image (`image`):** `.jpg`, `.jpeg`, `.png`, `.webp`, `.gif`, `.avif`, `.bmp`, `.tif`, `.tiff`, `.svg`.
   - **Video (`video`):** `.mp4`, `.m4v`, `.webm`, `.mkv`, `.mov`, `.avi`, `.ts`, `.m2ts`, `.ogv`.
   - **Audio (`audio`):** `.mp3`, `.flac`, `.wav`, `.aac`, `.m4a`, `.ogg`, `.opus`.
   - **Other (`other`):** everything else (cannot generate image/video thumbnail; returns `415 MEDIA_UNSUPPORTED`).
2. **SVG Content-Type Safety:**
   - SVG files are NEVER rendered dynamically by `image` as executable HTML; inline `/media/preview` serves SVG with strict security headers (`Content-Security-Policy: sandbox; default-src 'none'`, `X-Content-Type-Options: nosniff`) or download fallback, while SVG thumbnails either return sanitized inline SVG or placeholder icon metadata cleanly without script execution.
   - All inline media responses (`/media/preview`, `/media/thumbnail`) include `X-Content-Type-Options: nosniff`.

---

## 3. Image Thumbnail & EXIF Pipeline

`GET /api/v1/profiles/{profile_id}/buckets/{bucket}/media/thumbnail?key=...&size=sm|md|lg`

1. **Permission Check:** Enforces `read_object` via Permission Engine.
2. **Discrete Size Buckets:**
   - `sm`: max long edge `256px`
   - `md`: max long edge `512px` (default)
   - `lg`: max long edge `1024px`
3. **Cache Lookup:**
   - Fetches lightweight `HeadObject` (or uses cached metadata ETag if validated) to obtain `(etag, size, content_type)`.
   - Cache key: `sha256(profile_id, bucket, effective_key, etag, "thumb", size_bucket, output_format)`.
   - Checks L1 `moka` RAM cache, then L2 disk cache (`<cache_dir>/thumbnails/{prefix2}/{hash}.{webp|jpg}`).
   - Validates `If-None-Match` against strong ETag `"{hash}"` -> returns `304 Not Modified` immediately if matched.
4. **Source Guard & Single-Flight:**
   - Rejects image objects exceeding `max_image_thumb_bytes` (default `64 MiB`) with `413 MEDIA_TOO_LARGE`.
   - Concurrent misses for the identical cache key coalesce onto one worker via a single-flight coordinator (`DashMap<String, SharedFuture>` / `watch` channel).
5. **Decode, EXIF Bake & SIMD Resize:**
   - Decodes inside `tokio::task::spawn_blocking` (semaphore bounded to `num_cpus`).
   - Extracts EXIF orientation via `image::ImageDecoder::orientation()` (or `kamadak-exif`) and applies **`apply_orientation`** so portrait photos are upright before resizing.
   - Resizes preserving aspect ratio (never upscaling smaller images beyond original dimensions) using `fast_image_resize::Resizer` (`FilterType::Lanczos3`).
   - Encodes output to **WebP** (or JPEG fallback if request `Accept` header explicitly excludes `image/webp` and prefers JPEG).
   - Writes atomically to L2 disk cache, inserts into L1 `moka` cache, and schedules background LRU pruning when total thumbnail cache bytes exceed `thumbnail_cache_max_mb`.

---

## 4. Loopback-Only Ephemeral Range Proxy (`range_proxy.rs`)

Used by both `media/video_thumb.rs` (`specs/04`) and `streaming/tracks.rs`, `subtitles.rs`, `hls.rs` (`specs/05`) so **`ffmpeg` and `ffprobe` NEVER download entire multi-GB S3 video objects**:

1. At server startup, binds an internal Axum HTTP listener strictly on **`127.0.0.1:0`** (OS-assigned ephemeral port on loopback only, completely unreachable from outside the container/host).
2. Issues short-lived random 256-bit bearer tokens mapped in memory to `(S3Client, bucket, effective_key, known_size, etag)`.
3. Handles `HEAD` and `GET` with `Range: bytes=start-end` directly against S3 `GetObject(Range)` (reusing the read-ahead chunk buffer when enabled) and returns `206 Partial Content` + `Accept-Ranges: bytes` + `Content-Length`.
4. Token is invalidated cleanly via RAII drop guard as soon as the `ffmpeg`/`ffprobe` child process finishes.

---

## 5. Video Poster Thumbnails, Hover Storyboards & Folder Covers

### 5.1 Video Poster Thumbnail (Same `/media/thumbnail` Route)
1. Semaphore-bounded by `ffmpeg_max_concurrency` (default `2`).
2. Registers loopback Range proxy token -> obtains `http://127.0.0.1:<port>/r/{token}`.
3. Probes duration via `ffprobe` (or fast heuristic seek: try `-ss 5`, fallback to `-ss 0` if empty/black/short). Better: fast `ffprobe -show_entries format=duration` -> seek to `clamp(duration * 0.10, 1.0, 15.0)` seconds.
4. Runs `ffmpeg -hide_banner -loglevel error -ss {seek_sec} -i {proxy_url} -frames:v 1 -vf "scale='min({max_dim},iw)':'min({max_dim},ih)':force_original_aspect_ratio=decrease" -f image2pipe -vcodec libwebp -q:v 82 pipe:1` (or PNG/JPEG piped -> `image`/`fast_image_resize` if `libwebp` unavailable).
5. Caches poster bytes in the exact same L1/L2 cache with ETag semantics.

### 5.2 Hover Timeline Storyboard (`storyboard.vtt` + `storyboard.jpg`)
- `GET .../media/storyboard.vtt?key=...` & `GET .../media/storyboard.jpg?key=...`:
  - Generates a compact WebVTT cue sheet + single JPEG tile grid (`160x90` tiles, up to `60` evenly spaced frames, e.g., `10x6` grid) via one single-flight `ffmpeg` pass over the Range proxy (`fps=N/duration`), cached under `<cache_dir>/thumbnails/storyboards/{hash}.{jpg,vtt}`.
  - Each WebVTT cue points to `storyboard.jpg#xywh=x,y,w,h` matching standard media player conventions.

### 5.3 Classic Picasa Folder 2x2 Collage Cover
- `GET /api/v1/profiles/{profile_id}/buckets/{bucket}/media/folder-cover?prefix=...`:
  - Enforces `list_objects` + `read_object`.
  - Inspects the prefix (reusing cached `PrefixSnapshot` when present, else `ListObjectsV2(max_keys=40)`) and picks up to 4 image/video keys.
  - Returns `{ prefix, items: [{ key, etag, thumbnail_url }] }` (up to 4 items), allowing the UI to render a crisp 2x2 Picasa album collage with minimal backend CPU overhead (and cached per `(bucket, prefix)` with `index_ttl_secs`).

### 5.4 Structured Media Metadata & Inline Preview
- `GET .../media/metadata?key=...`:
  - For images: returns dimensions (`width`, `height`), orientation, format, and redacted EXIF struct (`camera_make`, `camera_model`, `lens_model`, `taken_at`, `iso`, `aperture`, `shutter_speed`, `focal_length_mm`; GPS coordinates omitted by default unless `include_gps=true` is explicitly requested).
  - For videos: delegates to `ffprobe` summary (codec, dimensions, duration, fps).
- `GET .../media/preview?key=...`:
  - Streams original image/audio with `Content-Disposition: inline`, `X-Content-Type-Options: nosniff`, `ETag`, and `Range` support for full-resolution Lightbox viewing.

---

## 6. HTTP Caching & Headers

All thumbnail, storyboard, and preview endpoints emit:
- `ETag: "{cache_hash}"`
- `Cache-Control: private, max-age=86400`
- `Vary: Accept` (on `/media/thumbnail`)
- `X-Content-Type-Options: nosniff`
- `304 Not Modified` when `If-None-Match` matches.

---

## 7. Use-Case Test Plan

1. **`test_exif_portrait_orientation_baked`:** Generates synthetic JPEG with landscape pixels (`400x200`) + EXIF Orientation tag `6` (90° CW), calls `/media/thumbnail?size=sm`, and verifies output WebP dimensions are upright portrait (`128x256`) and EXIF metadata returns camera fields.
2. **`test_discrete_size_buckets_and_etag_invalidation`:** Requests `sm`/`md`/`lg`, verifies bounding box aspect ratio preserved, updates S3 object content (new ETag), and confirms thumbnail cache regenerates cleanly while matching `If-None-Match` returns `304`.
3. **`test_single_flight_deduplication`:** Fires 20 concurrent `GET .../media/thumbnail` requests for the same uncached image key against a mock S3 counter, asserting S3 `GetObject` was called **exactly once**.
4. **`test_video_poster_and_storyboard_via_range_proxy`:** Generates a real 6-second synthetic MP4 via `ffmpeg`, serves it via mock S3 supporting `Range`, calls `/media/thumbnail` and `/media/storyboard.vtt` + `storyboard.jpg`, and asserts:
   - Valid WebP poster image returned.
   - Valid WebVTT with `#xywh=` tile coordinates and non-empty `storyboard.jpg`.
   - Loopback Range proxy fulfilled ranged reads rather than blindly buffering without range support.
5. **`test_thumbnail_disk_quota_eviction`:** Sets small quota (`16 MiB` or unit test limit), generates thumbnails exceeding limit, runs evictor, and verifies disk footprint shrinks cleanly below quota while keeping newest entries.
