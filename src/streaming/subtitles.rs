use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use moka::future::Cache;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::error::AppError;
use crate::media::cache::{compute_cache_hash, matches_if_none_match};

pub const MAX_SIDECAR_SUBTITLE_BYTES: u64 = 10 * 1024 * 1024;
const SUBTITLE_EXTRACT_TIMEOUT: Duration = Duration::from_secs(45);

/// Normalized WebVTT subtitle cache (`moka` memory cache bounded to 16 MiB).
#[derive(Clone)]
pub struct SubtitleCache {
    ram: Cache<String, Bytes>,
}

impl std::fmt::Debug for SubtitleCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitleCache").finish_non_exhaustive()
    }
}

impl Default for SubtitleCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleCache {
    pub fn new() -> Self {
        let ram = Cache::builder()
            .max_capacity(16 * 1024 * 1024)
            .weigher(|_k: &String, v: &Bytes| v.len().min(u32::MAX as usize) as u32)
            .time_to_idle(Duration::from_secs(1800))
            .build();
        Self { ram }
    }

    pub async fn get(&self, key: &str) -> Option<Bytes> {
        self.ram.get(key).await
    }

    pub async fn insert(&self, key: String, bytes: Bytes) {
        self.ram.insert(key, bytes).await;
    }
}

/// Converts SubRip (`.srt`) cue text cleanly into WebVTT without mutating cue body commas.
pub fn convert_srt_to_webvtt(raw_srt: &str) -> String {
    let cleaned = raw_srt
        .trim_start_matches('\u{FEFF}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut out = String::with_capacity(cleaned.len() + 16);
    out.push_str("WEBVTT\n\n");

    for line in cleaned.lines() {
        if line.contains("-->") {
            let converted_timing = convert_srt_timing_line(line);
            out.push_str(&converted_timing);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn convert_srt_timing_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == ','
            && idx > 0
            && idx + 1 < chars.len()
            && chars[idx - 1].is_ascii_digit()
            && chars[idx + 1].is_ascii_digit()
        {
            out.push('.');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Ensures sidecar `.vtt` begins with a valid `WEBVTT` header and normalized line endings.
pub fn normalize_vtt_bytes(raw: &[u8]) -> Result<Bytes, AppError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| AppError::media_unsupported("Sidecar WebVTT file is not valid UTF-8."))?;
    let trimmed = text.trim_start_matches('\u{FEFF}').replace("\r\n", "\n");
    if trimmed.trim_start().starts_with("WEBVTT") {
        Ok(Bytes::from(trimmed.into_bytes()))
    } else {
        Ok(Bytes::from(format!("WEBVTT\n\n{trimmed}").into_bytes()))
    }
}

/// Extracts an embedded text subtitle stream as WebVTT over the loopback Range proxy.
pub async fn extract_embedded_webvtt(
    ffmpeg_path: &str,
    proxy_url: &str,
    stream_index: u32,
    ffmpeg_sem: &Arc<Semaphore>,
) -> Result<Bytes, AppError> {
    let _permit = ffmpeg_sem
        .acquire()
        .await
        .map_err(|_| AppError::internal("FFmpeg semaphore closed."))?;

    let stream_spec = format!("0:{stream_index}");
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-seekable",
        "1",
        "-i",
        proxy_url,
        "-map",
        &stream_spec,
        "-f",
        "webvtt",
        "pipe:1",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let output = timeout(SUBTITLE_EXTRACT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| AppError::s3_timeout("ffmpeg timed out extracting subtitle track."))?
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AppError::ffmpeg_unavailable(format!(
                    "Required binary '{ffmpeg_path}' was not found on PATH."
                ))
            } else {
                AppError::internal(format!("Failed to invoke '{ffmpeg_path}': {err}"))
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::media_unsupported(format!(
            "Failed to extract embedded subtitle stream {stream_index}: {}",
            stderr.trim()
        )));
    }

    Ok(Bytes::from(output.stdout))
}

/// Reads an S3 subtitle sidecar stream up to `MAX_SIDECAR_SUBTITLE_BYTES`.
pub async fn read_bounded_subtitle_stream(body: ByteStream) -> Result<Bytes, AppError> {
    let mut reader = body.into_async_read();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 32 * 1024];

    loop {
        let n = reader.read(&mut chunk).await.map_err(|err| {
            AppError::s3_unreachable(format!("Failed reading subtitle file: {err}"))
        })?;
        if n == 0 {
            break;
        }
        if (buf.len() as u64).saturating_add(n as u64) > MAX_SIDECAR_SUBTITLE_BYTES {
            return Err(AppError::media_too_large(format!(
                "Subtitle file exceeds {MAX_SIDECAR_SUBTITLE_BYTES} byte limit."
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(Bytes::from(buf))
}

pub fn subtitle_cache_key(
    profile_id: &str,
    bucket: &str,
    key: &str,
    etag: &str,
    track_id: &str,
) -> String {
    compute_cache_hash(&[profile_id, bucket, key, etag, "subtitle", track_id])
}

pub fn webvtt_http_response(
    req_headers: &HeaderMap,
    cache_hash: &str,
    vtt_bytes: Option<Bytes>,
) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/vtt; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(val) = HeaderValue::from_str(&format!("\"{cache_hash}\"")) {
        headers.insert(header::ETAG, val);
    }

    if matches_if_none_match(req_headers, cache_hash) {
        return (StatusCode::NOT_MODIFIED, headers, Body::empty()).into_response();
    }

    let body_bytes = vtt_bytes.unwrap_or_default();
    if let Ok(val) = HeaderValue::from_str(&body_bytes.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    (StatusCode::OK, headers, Body::from(body_bytes)).into_response()
}
