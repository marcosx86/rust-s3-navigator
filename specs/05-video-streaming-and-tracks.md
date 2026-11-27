# `specs/05-video-streaming-and-tracks.md` — Video Range Streaming, Read-Ahead Buffer, Tracks & CMAF HLS

## 1. Purpose & Owned Files

Provides YouTube-grade backend video delivery: low-latency HTTP `206` Range streaming backed by an aligned S3 read-ahead chunk ring buffer, `ffprobe` track/chapter & sidecar subtitle inspection, WebVTT extraction/conversion, and on-the-fly HLS v7 (`fMP4` / CMAF) multi-audio remuxing with strictly gated optional transcoding.

### Owned Files
- `src/streaming/mod.rs`
- `src/streaming/range_reader.rs`
- `src/streaming/tracks.rs`
- `src/streaming/subtitles.rs`
- `src/streaming/hls.rs`
- `src/streaming/routes.rs`
- `tests/test_video_streaming.rs`

---

## 2. Direct Progressive Range Streaming & S3 Read-Ahead Buffer

`GET /api/v1/profiles/{profile_id}/buckets/{bucket}/video/stream?key=...`

1. **Permission & Header Contract:**
   - Enforces `read_object` via Permission Engine.
   - Fetches/caches object `(size, etag, last_modified, content_type)` via `HeadObject`.
   - Supports `HEAD` and `GET`.
   - Parses `Range` via `http-range-header`:
     - Single byte range (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`) -> **`206 Partial Content`**, `Content-Range: bytes {start}-{end}/{total}`, `Accept-Ranges: bytes`, `Content-Length`, `ETag`, `Last-Modified`.
     - Invalid / unsatisfiable range (e.g., `start >= total` when `total > 0`) -> **`416 Range Not Satisfiable`** with `Content-Range: bytes */{total}`.
     - Multi-range requests fall back cleanly to full `200 OK` or first range (explicitly documented; browsers issue single ranges for `<video>`).
     - Honors `If-Range`: if client sends `If-Range` not matching current `ETag`/`Last-Modified`, responds with `200 OK` full stream.
2. **Aligned S3 Read-Ahead Ring Buffer (`range_reader.rs`):**
   - Instead of sending one raw S3 `GetObject(Range)` per small browser HTTP range (which adds 30–100 ms S3 TTFB per seek/read), partitions the object logically into aligned fixed chunks of `stream_chunk_bytes` (default `2 MiB`).
   - Stores chunks in a global memory-bounded `moka` cache (`max_capacity = stream_cache_max_mb * 1024 * 1024`, default `128 MiB`) keyed by `(profile_id, bucket, effective_key, etag, chunk_index)` with single-flight coalescing so overlapping ranges never trigger duplicate S3 fetches.
   - Whenever chunk `N` is accessed sequentially or via seek, spawns background prefetch tasks (deduplicated) for chunks `N + 1 ..= N + stream_prefetch_chunks` (default `3` chunks = `6 MiB` ahead).
   - Serves requested arbitrary byte slice `[start..=end]` seamlessly across chunk boundaries as a zero-copy `Bytes` stream (`axum::body::Body::from_stream`).

---

## 3. Track, Chapter & Subtitle Sidecar Inspection

`GET /api/v1/profiles/{profile_id}/buckets/{bucket}/video/tracks?key=...`

1. Enforces `read_object`.
2. Runs `ffprobe -v quiet -print_format json -show_format -show_streams -show_chapters` over the loopback Range proxy (`specs/04` Section 4), bounded by `ffmpeg_max_concurrency` and cached by `(etag)` in memory.
3. Simultaneously scans the same S3 prefix (using cached `PrefixSnapshot` or narrow `ListObjectsV2(prefix=<dir><stem>)`) for sibling subtitle sidecars matching `<video_stem>*.vtt` or `<video_stem>*.srt`, parsing optional BCP-47 language tags (e.g. `movie.en.srt` -> `language: "en"`, `movie.pt-BR.vtt` -> `language: "pt-BR"`).
4. **Structured Response (`VideoTracksReport`):**
   - `container`: `{ format_name, duration_secs, size_bytes, bitrate_bps }`
   - `video_streams`: `[ { stream_index, codec_name, profile, width, height, fps, color_transfer, hdr, bitrate_bps, browser_native } ]`
   - `audio_streams`: `[ { stream_index, codec_name, language, title, channels, channel_layout, sample_rate_hz, bitrate_bps, default, browser_native } ]`
   - `subtitle_tracks`: `[ { id, source: "embedded" | "sidecar", stream_index?, sidecar_key?, format, language, label, default, forced } ]`
   - `chapters`: `[ { id, start_secs, end_secs, title } ]`
   - `playback_recommendation`:
     - `recommended_mode`: `"direct" | "hls_remux" | "hls_transcode" | "unsupported"`
     - `reasons`: `Vec<String>`
     - Logic:
       - Browser-native video codecs: `h264`, `vp8`, `vp9`, `av1` (plus `hevc`/`h265` flagged as `browser_native: "conditional"` — native on Safari/modern HW-accelerated Chromium, falls back if MSE rejects).
       - Browser-native containers for direct `<video>`: `mp4`/`mov`/`m4v` (with `h264`/`av1`/`vp9` + `aac`/`mp3`/`opus`/`flac`), `webm` (`vp8`/`vp9`/`av1` + `opus`/`vorbis`), `ogg`.
       - If container is direct-native AND `audio_streams.len() <= 1` AND both video/audio are browser-native -> `"direct"`.
       - If video is browser-native AND (`audio_streams.len() > 1` OR container is `matroska`/`mkv` OR audio needs AAC remux/lightweight audio transcode) -> `"hls_remux"`.
       - If video codec is non-browser-native (e.g., `mpeg2video`, `wmv3`, `prores`) -> `"hls_transcode"` when `transcode_enabled == true`, else `"unsupported"` (with clear UI message recommending download or enabling `S3NAV_TRANSCODE_ENABLED=true`).

---

## 4. Subtitle Extraction & WebVTT Normalization

`GET /api/v1/profiles/{profile_id}/buckets/{bucket}/video/subtitles/{track_id}.vtt?key=...`

- **`sidecar-vtt`:** Streams sidecar `.vtt` directly from S3 with `Content-Type: text/vtt; charset=utf-8`.
- **`sidecar-srt`:** Fetches sidecar `.srt` (capped at `10 MiB`), converts `HH:MM:SS,mmm` timestamps -> `HH:MM:SS.mmm` + prepends `WEBVTT\n\n` in pure Rust, caches in `moka`.
- **`embedded-{stream_index}`:** Extracts text subtitle stream via `ffmpeg -i {loopback_proxy_url} -map 0:{stream_index} -f webvtt pipe:1` (`subrip`, `ass`, `ssa`, `mov_text`, `webvtt`), cached on disk/memory by `(etag, track_id)`. (Bitmap subtitles like PGS/VobSub are marked `extractable: false` in `subtitle_tracks` with clear UI note).

---

## 5. On-The-Fly MSE / HLS v7 (`fMP4` / CMAF) Engine

### 5.1 Session Lifecycle API
- `POST /api/v1/profiles/{profile_id}/buckets/{bucket}/video/hls/sessions`
  - Request body: `{ key, mode?: "auto" | "remux" | "transcode", quality?: "original" | "1080p" | "720p" | "480p", audio_stream_indexes?: Vec<u32> }`
  - Enforces `read_object` and rejects `mode == "transcode"` with `403`/`400` if `transcode_enabled == false`.
  - Deduplicates/reuses active identical sessions for `(profile_id, bucket, effective_key, etag, mode, quality)`!
  - Returns `201`/`200`: `{ session_id, master_playlist_url: "/api/v1/video/hls/{session_id}/master.m3u8", mode, status: "ready" | "building", audio_tracks, video_renditions }`.
- `GET /api/v1/video/hls/{session_id}/master.m3u8`
- `GET /api/v1/video/hls/{session_id}/{rendition}/{file}` (`playlist.m3u8`, `init.mp4`, `seg_*.m4s`)
- `DELETE /api/v1/video/hls/{session_id}` (terminates active FFmpeg process if running & deletes `<cache_dir>/remux/{session_id}`).

### 5.2 Multi-Audio CMAF Packaging Architecture
- **Remux Fast Path (`-c:v copy`):**
  - Packages video + selected/all audio streams as **HLS v7 (`EXT-X-VERSION:7`) with `fMP4` (`-hls_segment_type fmp4`)** and **4-second target segments (`-hls_time 4`)** into `<cache_dir>/remux/{session_id}/`.
  - Emits `#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",...` in `master.m3u8` for each audio stream so `hls.js` (`hls.audioTrack = idx`) and Safari natively switch audio tracks instantaneously without reloading the video stream!
  - If an audio track codec is incompatible with `fMP4`/MSE (e.g., AC-3/EAC-3/DTS/TrueHD in an MKV), **auto-transcodes only audio (`-c:v copy -c:a aac -b:a 192k`)** so playback remains near-zero CPU!
- **Progressive Playlist Readiness & Range-Proxied Input:**
  - `ffmpeg` reads via the internal loopback Range proxy (`specs/04`) so remuxing begins immediately without waiting for full S3 object download.
  - Uses `-hls_playlist_type event` during generation and atomic `.tmp` playlist writes (or waits for `init.mp4` + first 2 segments / EOF for small files, bounded cleanly) so `hls.js` starts playback in <1–2 seconds while subsequent segments continue writing.
- **Resource & Lifecycle Controls:**
  - Bounded by `ffmpeg_max_concurrency` semaphore (`2` by default).
  - Background reaper runs every `30s`: evicts sessions idle longer than `remux_session_ttl_secs` (`600s`), kills orphaned child processes, and enforces `remux_cache_max_mb` (`2048 MiB`).

---

## 6. Use-Case Test Plan

1. **`test_range_streaming_206_416_if_range`:** Verifies full `200`, `Range: bytes=0-99` (`206`), suffix `bytes=-50`, open `bytes=100-`, matching vs mismatched `If-Range`, and out-of-bounds `bytes=999999-` (`416 Content-Range: bytes */N`) byte-exact against S3 fixture.
2. **`test_read_ahead_chunk_coalescing`:** Streams sequentially in small 64 KiB reads across a 5 MiB object with `stream_chunk_bytes=1 MiB, prefetch=2`; verifies S3 backend receives aligned 1 MiB chunk reads rather than dozens of tiny requests.
3. **`test_ffprobe_multi_audio_subtitle_and_sidecar_discovery`:** Creates a synthetic MP4/MKV containing 1 H.264 video stream, 2 AAC audio tracks (`eng`, `spa`), 1 chapter, and 1 embedded subtitle, plus a sibling `.srt` in S3; verifies `GET .../video/tracks` detects all tracks, languages, chapters, sidecar, and recommends `hls_remux`.
4. **`test_subtitle_srt_to_webvtt_and_embedded_extraction`:** Verifies `.srt` sidecar converts to valid `WEBVTT` and embedded subtitle extracts to valid `WEBVTT` via Range proxy.
5. **`test_hls_fmp4_multi_audio_session_and_cleanup`:** Posts `/video/hls/sessions` for the multi-audio synthetic video, validates `master.m3u8` contains `#EXT-X-MEDIA:TYPE=AUDIO` entries, fetches `init.mp4` and `.m4s` segment (`200 OK`, non-empty `moof`/`mdat`), and calls `DELETE .../hls/{session_id}` verifying directory cleanup.
6. **`test_transcode_disabled_rejected`:** When `transcode_enabled=false`, requesting `mode="transcode"` returns `403`/`400` without spawning FFmpeg.
