use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::error::{AppError, ErrorCode};
use crate::media::classify::{ThumbFormat, ThumbSize};
use crate::media::image_thumb::generate_image_thumbnail_blocking;

const FFMPEG_OP_TIMEOUT: Duration = Duration::from_secs(45);
const STORYBOARD_TILE_W: u32 = 160;
const STORYBOARD_TILE_H: u32 = 90;
const STORYBOARD_MAX_FRAMES: u32 = 60;
const STORYBOARD_COLS: u32 = 10;

/// Condensed `ffprobe` stream info extracted for video metadata and thumbnail generation.
#[derive(Debug, Clone)]
pub struct VideoProbeInfo {
    pub format_name: Option<String>,
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub bitrate_bps: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct FfprobeRaw {
    #[serde(default)]
    format: Option<FfprobeFormat>,
    #[serde(default)]
    streams: Vec<FfprobeStream>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    format_name: Option<String>,
    duration: Option<String>,
    bit_rate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
}

/// Runs `ffprobe` over the loopback Range proxy and extracts video format, dimensions, and codecs.
pub async fn probe_video_info(
    ffprobe_path: &str,
    proxy_url: &str,
    ffmpeg_sem: &Arc<Semaphore>,
) -> Result<VideoProbeInfo, AppError> {
    let _permit = ffmpeg_sem
        .acquire()
        .await
        .map_err(|_| AppError::internal("FFmpeg semaphore closed."))?;

    let mut cmd = Command::new(ffprobe_path);
    cmd.args([
        "-v",
        "quiet",
        "-seekable",
        "1",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        proxy_url,
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let output = timeout(FFMPEG_OP_TIMEOUT, cmd.output())
        .await
        .map_err(|_| AppError::s3_timeout("ffprobe timed out reading media stream."))?
        .map_err(|err| map_spawn_error(ffprobe_path, &err))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::media_unsupported(format!(
            "ffprobe could not inspect video stream: {}",
            stderr.trim()
        )));
    }

    let parsed: FfprobeRaw = serde_json::from_slice(&output.stdout).map_err(|err| {
        AppError::media_unsupported(format!("Malformed ffprobe JSON output: {err}"))
    })?;

    let format_name = parsed
        .format
        .as_ref()
        .and_then(|f| f.format_name.as_ref())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let duration_secs = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    let bitrate_bps = parsed
        .format
        .as_ref()
        .and_then(|f| f.bit_rate.as_deref())
        .and_then(|s| s.parse::<u64>().ok());

    let video = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("video"));
    let audio = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));

    Ok(VideoProbeInfo {
        format_name,
        duration_secs,
        width: video.and_then(|v| v.width),
        height: video.and_then(|v| v.height),
        fps: video.and_then(|v| {
            parse_fps(v.avg_frame_rate.as_deref()).or_else(|| parse_fps(v.r_frame_rate.as_deref()))
        }),
        video_codec: video.and_then(|v| v.codec_name.clone()),
        audio_codec: audio.and_then(|a| a.codec_name.clone()),
        bitrate_bps,
    })
}

/// Extracts a single scaled poster frame (WebP or JPEG) via `ffmpeg` reading from the Range proxy.
pub async fn extract_video_poster(
    ffmpeg_path: &str,
    ffprobe_path: &str,
    proxy_url: &str,
    size: ThumbSize,
    format: ThumbFormat,
    ffmpeg_sem: &Arc<Semaphore>,
) -> Result<Bytes, AppError> {
    let seek_sec = match probe_video_info(ffprobe_path, proxy_url, ffmpeg_sem).await {
        Ok(info) => match info.duration_secs {
            Some(dur) if dur > 1.5 => (dur * 0.10).clamp(1.0, 15.0).min((dur - 0.2).max(0.0)),
            _ => 0.0,
        },
        Err(err) if err.code == ErrorCode::FfmpegUnavailable => return Err(err),
        Err(_) => 0.0,
    };

    let res = run_ffmpeg_poster(ffmpeg_path, proxy_url, seek_sec, size, format, ffmpeg_sem).await;
    if res.is_err() && seek_sec > 0.0 {
        return run_ffmpeg_poster(ffmpeg_path, proxy_url, 0.0, size, format, ffmpeg_sem).await;
    }
    res
}

async fn run_ffmpeg_poster(
    ffmpeg_path: &str,
    proxy_url: &str,
    seek_sec: f64,
    size: ThumbSize,
    format: ThumbFormat,
    ffmpeg_sem: &Arc<Semaphore>,
) -> Result<Bytes, AppError> {
    let _permit = ffmpeg_sem
        .acquire()
        .await
        .map_err(|_| AppError::internal("FFmpeg semaphore closed."))?;

    let max_dim = size.max_edge();
    let vf = format!(
        "scale='min({max_dim},iw)':'min({max_dim},ih)':force_original_aspect_ratio=decrease"
    );
    let seek_str = format!("{seek_sec:.3}");

    match format {
        ThumbFormat::Webp | ThumbFormat::Svg => {
            if let Ok(bytes) = invoke_ffmpeg_frame(
                ffmpeg_path,
                proxy_url,
                &seek_str,
                &vf,
                &["-vcodec", "libwebp", "-q:v", "82"],
            )
            .await
            {
                return Ok(bytes);
            }

            // Fallback when FFmpeg build lacks libwebp: decode PNG pipe and encode lossless WebP in Rust.
            let png_bytes =
                invoke_ffmpeg_frame(ffmpeg_path, proxy_url, &seek_str, &vf, &["-vcodec", "png"])
                    .await?;
            tokio::task::spawn_blocking(move || {
                generate_image_thumbnail_blocking(&png_bytes, size, ThumbFormat::Webp)
            })
            .await
            .map_err(|err| AppError::internal(format!("Poster re-encode join error: {err}")))?
        }
        ThumbFormat::Jpeg => {
            invoke_ffmpeg_frame(
                ffmpeg_path,
                proxy_url,
                &seek_str,
                &vf,
                &["-vcodec", "mjpeg", "-q:v", "4"],
            )
            .await
        }
    }
}

async fn invoke_ffmpeg_frame(
    ffmpeg_path: &str,
    proxy_url: &str,
    seek_str: &str,
    vf: &str,
    codec_args: &[&str],
) -> Result<Bytes, AppError> {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-seekable",
        "1",
        "-ss",
        seek_str,
        "-i",
        proxy_url,
        "-frames:v",
        "1",
        "-vf",
        vf,
        "-f",
        "image2pipe",
    ])
    .args(codec_args)
    .arg("pipe:1")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let output = timeout(FFMPEG_OP_TIMEOUT, cmd.output())
        .await
        .map_err(|_| AppError::s3_timeout("ffmpeg timed out generating video poster."))?
        .map_err(|err| map_spawn_error(ffmpeg_path, &err))?;

    if !output.status.success() || output.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::media_unsupported(format!(
            "ffmpeg failed to extract video frame: {}",
            stderr.trim()
        )));
    }
    Ok(Bytes::from(output.stdout))
}

/// Generates a single-sprite `160x90` tiled JPEG storyboard + WebVTT `#xywh=` cue sheet in one FFmpeg pass.
pub async fn generate_storyboard(
    ffmpeg_path: &str,
    ffprobe_path: &str,
    proxy_url: &str,
    ffmpeg_sem: &Arc<Semaphore>,
) -> Result<(Bytes, Bytes), AppError> {
    let info = probe_video_info(ffprobe_path, proxy_url, ffmpeg_sem).await?;
    if info.video_codec.is_none() {
        return Err(AppError::media_unsupported(
            "Object does not contain a decodable video stream.",
        ));
    }

    let duration = info.duration_secs.unwrap_or(1.0).max(0.5);
    let frame_count = if duration <= 60.0 {
        (duration.ceil() as u32).clamp(1, STORYBOARD_MAX_FRAMES)
    } else {
        STORYBOARD_MAX_FRAMES
    };
    let cols = frame_count.min(STORYBOARD_COLS);
    let rows = frame_count.div_ceil(cols);

    let vf = format!(
        "fps={frame_count}/{duration:.6}:start_time=0,scale={STORYBOARD_TILE_W}:{STORYBOARD_TILE_H}:force_original_aspect_ratio=decrease,pad={STORYBOARD_TILE_W}:{STORYBOARD_TILE_H}:(ow-iw)/2:(oh-ih)/2:black,tile={cols}x{rows}"
    );

    let jpg_bytes = {
        let _permit = ffmpeg_sem
            .acquire()
            .await
            .map_err(|_| AppError::internal("FFmpeg semaphore closed."))?;

        let mut cmd = Command::new(ffmpeg_path);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-seekable",
            "1",
            "-i",
            proxy_url,
            "-vf",
            &vf,
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-q:v",
            "5",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        let output = timeout(FFMPEG_OP_TIMEOUT, cmd.output())
            .await
            .map_err(|_| AppError::s3_timeout("ffmpeg timed out generating storyboard."))?
            .map_err(|err| map_spawn_error(ffmpeg_path, &err))?;

        if !output.status.success() || output.stdout.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AppError::media_unsupported(format!(
                "ffmpeg failed to render storyboard sprite: {}",
                stderr.trim()
            )));
        }
        Bytes::from(output.stdout)
    };

    let interval = duration / f64::from(frame_count);
    let mut vtt = String::from("WEBVTT\n\n");
    for idx in 0..frame_count {
        let start = f64::from(idx) * interval;
        let end = (f64::from(idx + 1) * interval).min(duration);
        let col = idx % cols;
        let row = idx / cols;
        let x = col * STORYBOARD_TILE_W;
        let y = row * STORYBOARD_TILE_H;
        vtt.push_str(&format!(
            "{} --> {}\nstoryboard.jpg#xywh={x},{y},{STORYBOARD_TILE_W},{STORYBOARD_TILE_H}\n\n",
            format_vtt_timestamp(start),
            format_vtt_timestamp(end),
        ));
    }

    Ok((jpg_bytes, Bytes::from(vtt.into_bytes())))
}

fn parse_fps(raw: Option<&str>) -> Option<f64> {
    let text = raw?.trim();
    if let Some((num_s, den_s)) = text.split_once('/') {
        let num = num_s.parse::<f64>().ok()?;
        let den = den_s.parse::<f64>().ok()?;
        if den > 0.0 && num > 0.0 {
            let fps = num / den;
            return Some((fps * 1000.0).round() / 1000.0);
        }
        return None;
    }
    text.parse::<f64>().ok().filter(|v| *v > 0.0)
}

fn format_vtt_timestamp(secs: f64) -> String {
    let total_ms = (secs.max(0.0) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn map_spawn_error(bin: &str, err: &std::io::Error) -> AppError {
    if err.kind() == std::io::ErrorKind::NotFound {
        AppError::ffmpeg_unavailable(format!("Required binary '{bin}' was not found on PATH."))
    } else {
        AppError::internal(format!("Failed to invoke '{bin}': {err}"))
    }
}
