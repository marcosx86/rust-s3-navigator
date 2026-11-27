# `specs/07-ui-youtube-grade-video-player.md` — YouTube-Grade Browser-Native Video Player

## 1. Purpose & Owned Files

Specifies the custom video player inside `../rust-s3-navigator-ui`, built strictly around a real DOM HTML5 `<video>` element for full browser-native API and browser-extension compatibility while delivering YouTube-grade buffering optimizations, Stats for Nerds telemetry, advanced speed controls, segment A-B looping, and multi-stream selection.

### Owned Files (`../rust-s3-navigator-ui`)
- `src/features/player/VideoPlayer.tsx`
- `src/features/player/transport.ts` (Direct Range vs `hls.js` MSE transport controller)
- `src/features/player/storyboard.ts` (WebVTT sprite cue parser)
- `src/features/player/useVideoStats.ts` (`requestVideoFrameCallback` + `getVideoPlaybackQuality` + throughput/buffer ring buffers)
- `src/features/player/useAbLoop.ts` (Video/Playlist/A-B loop engine)
- `src/features/player/StatsForNerdsOverlay.tsx`
- `src/features/player/SettingsPopover.tsx` (Quality/Mode, Audio Track, Subtitles + styling, Speed, Gain Boost, Native Controls toggle)
- `src/features/player/TimelineScrubber.tsx` (Buffered ranges, chapters, A-B loop range, hover storyboard tooltip)
- `tests/player/*` (Vitest suites)
- `e2e/player.spec.ts` (Playwright E2E suite)

---

## 2. Browser-Native Core & Extension Compatibility

1. **Real DOM `<video>` Element:**
   - Renders a standard `<video ref={videoRef} playsInline crossOrigin="same-origin">` inside the player container (never wrapped in an isolated Shadow DOM or custom canvas-only renderer), ensuring third-party browser extensions (speed boosters, Video Speed Controller, SponsorBlock-style overlays, screenshot extensions, PiP enhancers) attach directly to the live `<video>` element and observe standard `ratechange`, `play`, `seeked`, and `loadedmetadata` events.
   - Includes a **"Native Browser Controls"** toggle in Settings (`<video controls>`) allowing instant switch to pure browser chrome if desired.
2. **Native Browser APIs Integrated:**
   - **Media Source Extensions (`hls.js`) + Safari Native HLS Fallback + Direct Range `<video src>`**
   - **Picture-in-Picture:** `video.requestPictureInPicture()` / `document.exitPictureInPicture()`
   - **Media Session API:** Registers `navigator.mediaSession.metadata` (filename, bucket/prefix album, poster thumbnail URL) and action handlers (`play`, `pause`, `seekbackward`, `seekforward`, `previoustrack`, `nexttrack`, `seekto`) for OS lockscreen/media-key integration.
   - **Fullscreen API** (`container.requestFullscreen()`) + Theater Mode toggle (`T`)
   - **Native `<track kind="subtitles">` Elements:** Feeds backend WebVTT tracks cleanly so captions work both in custom overlay/native rendering and in Fullscreen/PiP.
   - **Playback Metrics APIs:** `video.getVideoPlaybackQuality()` (`droppedVideoFrames`, `totalVideoFrames`) and `video.requestVideoFrameCallback()` (exact FPS & frame timing) with graceful fallback when unsupported.
   - **Pitch Control (`video.preservesPitch` / `mozPreservesPitch` / `webkitPreservesPitch`)**
   - **Web Audio API Audio Boost (`AudioContext` + `MediaElementAudioSourceNode` + `GainNode`):** Lazily wired ONLY when user adjusts gain above `100%` (up to `200%`), keeping default `100%` playback zero-overhead and avoiding CORS/autoplay friction.

---

## 3. Dual Transport & Buffering Optimization

### 3.1 Automatic Transport Selection (`transport.ts`)
1. On load, queries `GET .../video/tracks?key=...` (`specs/05`).
2. **Direct Progressive Range Mode:** Used when `playback_recommendation.recommended_mode === "direct"` (single-audio browser-native MP4/WebM/OGG) — binds `<video src="/api/v1/.../video/stream?key=...">` directly (zero transcode/remux delay, instant seek via backend read-ahead ring buffer).
3. **MSE HLS Mode (`hls.js`):** Used when `recommended_mode === "hls_remux"` (MKV, multi-audio streams, non-native audio auto-remuxed to AAC) or when the user selects a non-default audio track or quality tier:
   - Calls `POST .../video/hls/sessions` -> attaches `master.m3u8` to `hls.js`.
   - Configures tuned `hls.js` buffer settings (`maxBufferLength: 30`, `maxMaxBufferLength: 120`, `backBufferLength: 30`, `fragLoadingMaxRetry: 4`, automatic stall nudge + `recoverMediaError()`).
   - Tracks fragment download durations (`FRAG_LOADED`) to measure real connection bandwidth in Mbps.
   - On `hls.destroy()` / unmount / video switch, sends best-effort `DELETE /api/v1/video/hls/{session_id}` (or `navigator.sendBeacon` / fetch keepalive) so backend remux cache reclaims eagerly.
   - Automatic fallback: if MSE fails fatally on a container that also has a direct stream, cleanly notifies and falls back to Direct Range when feasible.

### 3.2 YouTube-Grade Timeline Scrubber & Hover Storyboard
- Multi-layer progress bar rendering:
  1. **Buffered Ranges Layer:** Reads `video.buffered` `TimeRanges` (`#ffffff4d`) so user clearly sees ahead-buffered intervals.
  2. **Played Progress Layer** + **Hover Seek Preview Ghost Bar**.
  3. **Chapter Ticks & Title Tooltip:** Overlaid from `tracks.chapters`.
  4. **A-B Loop Highlight Segment:** Distinct accent span + draggable `A` and `B` marker pins when active.
- **Hover Storyboard Preview:** Lazily loads `/media/storyboard.vtt` + `storyboard.jpg` on first scrub/hover (`storyboard.ts`), displaying the exact cropped video frame (`background-position: -x -y`) + timestamp + chapter title above the hovered cursor position!

---

## 4. Stats for Nerds (`Shift+I` or Context Menu)

Movable/dismissible translucent telemetry HUD displaying real-time playback diagnostics (updated at `500 ms` cadence with 60-sample rolling ring buffers):

| Metric | Source / Computation |
| :--- | :--- |
| **Video ID / S3 Key** | Bucket + truncated S3 Key + ETag (`Copy Debug Info` button copies full JSON) |
| **Transport / Stream Mode** | `Direct Range` / `MSE HLS (Remux)` / `MSE HLS (Transcode)` / `Native HLS` |
| **Viewport / Frames** | `{clientWidth}x{clientHeight}@{dpr}` & `{dropped} dropped of {total} ({dropPct}%)` via `getVideoPlaybackQuality()` |
| **Current / Optimal Res** | `{videoWidth}x{videoHeight}@{measuredFps}` (detected via `requestVideoFrameCallback` or `ffprobe` fps) |
| **Codecs** | Video codec + Audio codec & channels from `/video/tracks` |
| **Connection Speed** | Rolling Mbps (measured from `hls.js` `FRAG_LOADED` stats or `navigator.connection` / direct byte-rate estimate) + **Live SVG Sparkline** |
| **Buffer Health** | Seconds buffered ahead of `video.currentTime` (`end_of_active_buffered_range - currentTime`) + **Live SVG Sparkline** |
| **Playback State** | Speed (`1.25x`, Pitch Preserved), Volume / Gain Boost %, Active Audio & Subtitle Tracks, Active A-B Loop |

---

## 5. Advanced Speed Controls

1. **Presets + Precision Continuous Control:**
   - One-click presets: `0.25x`, `0.5x`, `0.75x`, `1x`, `1.25x`, `1.5x`, `1.75x`, `2x`, `3x`.
   - Precision slider (`0.10x` to `4.00x`, step `0.05x`) + `-`/`+` nudge buttons.
   - **Pitch Preservation Toggle:** Sets `video.preservesPitch` (default `true`).
2. **Hold-Spacebar Temporary `2x` Speed:**
   - Pressing and holding `Space` (> `250 ms` hold threshold) temporarily sets `playbackRate = 2.0` while showing a sleek top-center `2x >>` HUD pill, and restores the prior speed cleanly on `keyup`! Quick tap `Space` (< `250 ms`) toggles Play/Pause normally.
3. **Frame-by-Frame Stepping & Keyboard Shortcuts:**
   - `,` (step back 1 frame = `-1 / fps` when paused, pausing if playing) / `.` (step forward 1 frame = `+1 / fps`).
   - Full YouTube shortcut parity: `K` / `Space` (play/pause), `J` (`-10s`), `L` (`+10s`), `←` (`-5s`), `→` (`+5s`), `↑`/`↓` (volume ±5%), `M` (mute), `F` (fullscreen), `T` (theater), `I` (PiP / mini), `Shift+I` (Stats for Nerds), `C` (toggle captions), `0`–`9` (seek 0%–90%), `<` / `>` (`Shift+,` / `Shift+.` decrease/increase speed).

---

## 6. Loop Controls (Single, Playlist & A-B Segment)

1. **Loop Mode Cycle Button:** `Off` -> `Loop Video` (`video.loop = true`) -> `Loop Playlist` (auto-advances to next video in active Picasa folder gallery and wraps cleanly).
2. **Precision A-B Segment Loop (`useAbLoop.ts`):**
   - Shortcuts `[` sets Point A at `currentTime`, `]` sets Point B at `currentTime`, `\` clears A-B loop.
   - Interactive UI bar/popover allowing: Set A / Set B at playhead, drag `A` and `B` timeline handles, fine-tune `mm:ss.ms` timestamps, view active **loop iteration counter**, and one-click clear.
   - Enforces `A < B` (minimum `0.25s` span; swaps or clamps cleanly) and runs an exact loop clamp via `requestAnimationFrame` while playing so when `currentTime >= B` (or user scrubs past `B` while A-B active), playback seeks cleanly back to `A`.

---

## 7. Stream Selection & Player Settings Popover

Gear menu (`Settings`) organizes cleanly into sub-panels:
1. **Playback Quality / Mode:** `Auto`, `Direct Original`, `HLS Remux (Original Video)`, plus Transcode tiers (`1080p`, `720p`, `480p`) shown only when `/api/v1/system/capabilities` reports `transcode_enabled: true`.
2. **Audio Track:** Lists every audio stream (`English (5.1 AAC)`, `Japanese (2.0 FLAC)`). If currently in `Direct` mode on a multi-audio file and user chooses a secondary track, transparently spins up an `hls_remux` session preserving current `currentTime` and playback state!
3. **Subtitles / Captions:** `Off` + every embedded & sidecar track (with `Sidecar` / `Embedded` badge), plus live **Caption Styling** (Font Size `75%–150%`, Background Opacity `0%–90%`, Text Edge).
4. **Audio Gain Boost:** `100%` (Unity) to `200%` (+6 dB) Web Audio slider.
5. **Buffer Target & Native Controls:** Buffer target preset (`Low Latency 15s`, `Balanced 30s`, `Aggressive 90s`) and `Use Native Browser Controls` toggle.

---

## 8. Use-Case Test Plan

1. **Vitest — `transport.test.ts`:** Verifies Direct vs `hls_remux` vs `hls_transcode` selection logic across MP4 single-audio, MP4 multi-audio, MKV, and `transcode_enabled=false` scenarios.
2. **Vitest — `ab-loop.test.ts`:** Tests `[` / `]` point setting, clamping/swapping when `B <= A`, minimum span guard, iteration counting, and reset on video change.
3. **Vitest — `speed-and-storyboard.test.ts`:** Verifies WebVTT `#xywh=` storyboard cue lookup for arbitrary hover timestamps, `0.10x`–`4.00x` speed clamping, `preservesPitch`, and Stats for Nerds sparkline ring-buffer math.
4. **Playwright E2E — `player.spec.ts`:**
   - Opens synthetic multi-audio/chapter/subtitle MP4/MKV in player, verifies `<video>` exists in light DOM and advances `currentTime`.
   - Presses `Shift+I` -> verifies Stats for Nerds renders resolution, codecs, buffer health, and SVG sparklines.
   - Switches audio track & toggles WebVTT captions.
   - Sets A-B loop (`[` at `1s`, `]` at `2.5s`), lets playback run, and asserts `currentTime` wraps back into `[1.0, 2.5)` and loop counter increments.
   - Tests speed presets + hold-Spacebar `2x` boost + `.` / `,` frame stepping.
