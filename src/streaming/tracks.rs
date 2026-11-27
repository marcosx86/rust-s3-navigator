use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use utoipa::ToSchema;

use crate::config::EffectiveProfile;
use crate::error::AppError;
use crate::media::classify::extension_lower;
use crate::navigation::NavigationService;
use crate::s3::S3ClientFactory;

const FFPROBE_TRACKS_TIMEOUT: Duration = Duration::from_secs(45);

/// Level of native browser playback compatibility for a codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserNativeSupport {
    Native,
    Conditional,
    Unsupported,
}

/// Recommended transport mode selected from container/stream compatibility inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackMode {
    Direct,
    HlsRemux,
    HlsTranscode,
    Unsupported,
}

/// Origin of a subtitle track (`embedded` in container vs `sidecar` S3 `.vtt`/`.srt` file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleSource {
    Embedded,
    Sidecar,
}

/// Container-level metadata from `ffprobe`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ContainerInfo {
    pub format_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
}

/// Video stream entry inside [`VideoTracksReport`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VideoStreamInfo {
    pub stream_index: u32,
    pub codec_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_transfer: Option<String>,
    pub hdr: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
    pub browser_native: BrowserNativeSupport,
}

/// Audio stream entry inside [`VideoTracksReport`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AudioStreamInfo {
    pub stream_index: u32,
    pub codec_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub channels: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_layout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
    pub default: bool,
    pub browser_native: BrowserNativeSupport,
}

/// Embedded or sibling sidecar subtitle track descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubtitleTrackInfo {
    pub id: String,
    pub source: SubtitleSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidecar_key: Option<String>,
    pub format: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub label: String,
    pub default: bool,
    pub forced: bool,
    pub extractable: bool,
}

/// Video chapter cue parsed from container metadata.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChapterInfo {
    pub id: u32,
    pub start_secs: f64,
    pub end_secs: f64,
    pub title: String,
}

/// Playback transport recommendation paired with human-readable reasons.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlaybackRecommendation {
    pub recommended_mode: PlaybackMode,
    pub reasons: Vec<String>,
}

/// Full container, video, audio, subtitle, and chapter report returned by `GET .../video/tracks`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VideoTracksReport {
    pub bucket: String,
    pub key: String,
    pub etag: String,
    pub container: ContainerInfo,
    pub video_streams: Vec<VideoStreamInfo>,
    pub audio_streams: Vec<AudioStreamInfo>,
    pub subtitle_tracks: Vec<SubtitleTrackInfo>,
    pub chapters: Vec<ChapterInfo>,
    pub playback_recommendation: PlaybackRecommendation,
}

#[derive(Debug, Deserialize)]
struct FfprobeFullRaw {
    #[serde(default)]
    format: Option<FfprobeFormatRaw>,
    #[serde(default)]
    streams: Vec<FfprobeStreamRaw>,
    #[serde(default)]
    chapters: Vec<FfprobeChapterRaw>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormatRaw {
    format_name: Option<String>,
    duration: Option<String>,
    size: Option<String>,
    bit_rate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeDispositionRaw {
    #[serde(default)]
    default: i64,
    #[serde(default)]
    forced: i64,
    #[serde(default)]
    attached_pic: i64,
}

#[derive(Debug, Deserialize)]
struct FfprobeStreamRaw {
    index: u32,
    codec_type: Option<String>,
    codec_name: Option<String>,
    profile: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    r_frame_rate: Option<String>,
    avg_frame_rate: Option<String>,
    color_transfer: Option<String>,
    bit_rate: Option<String>,
    channels: Option<u32>,
    channel_layout: Option<String>,
    sample_rate: Option<String>,
    #[serde(default)]
    disposition: Option<FfprobeDispositionRaw>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeChapterRaw {
    #[serde(default)]
    id: i64,
    start_time: Option<String>,
    end_time: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

/// Inspects container streams/chapters via `ffprobe` over loopback Range proxy and scans S3 for `.vtt`/`.srt` sidecars.
#[allow(clippy::too_many_arguments)]
pub async fn inspect_video_tracks(
    s3: &Arc<S3ClientFactory>,
    navigation: &Arc<NavigationService>,
    ffmpeg_sem: &Arc<Semaphore>,
    ffprobe_path: &str,
    transcode_enabled: bool,
    profile: &EffectiveProfile,
    bucket: &str,
    key: &str,
    etag: &str,
    object_size: u64,
    proxy_url: &str,
) -> Result<VideoTracksReport, AppError> {
    let (probe_res, sidecar_keys) = tokio::join!(
        run_ffprobe_full(ffprobe_path, proxy_url, ffmpeg_sem),
        discover_sidecar_subtitles(s3, navigation, profile, bucket, key),
    );
    let raw = probe_res?;

    let format_name = raw
        .format
        .as_ref()
        .and_then(|f| f.format_name.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let duration_secs = raw
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    let probed_size = raw
        .format
        .as_ref()
        .and_then(|f| f.size.as_deref())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(object_size);
    let bitrate_bps = raw
        .format
        .as_ref()
        .and_then(|f| f.bit_rate.as_deref())
        .and_then(|s| s.parse::<u64>().ok());

    let mut video_streams = Vec::new();
    let mut audio_streams = Vec::new();
    let mut subtitle_tracks = Vec::new();

    for stream in raw.streams {
        let codec_type = stream.codec_type.as_deref().unwrap_or("");
        let attached_pic = stream
            .disposition
            .as_ref()
            .is_some_and(|d| d.attached_pic != 0);
        if attached_pic {
            continue;
        }
        let codec_name = stream
            .codec_name
            .unwrap_or_else(|| "unknown".to_string())
            .to_ascii_lowercase();
        let default = stream.disposition.as_ref().is_some_and(|d| d.default != 0);
        let forced = stream.disposition.as_ref().is_some_and(|d| d.forced != 0);
        let language = find_tag(&stream.tags, &["language", "LANGUAGE"]).map(str::to_string);
        let title = find_tag(&stream.tags, &["title", "TITLE"]).map(str::to_string);
        let stream_bitrate = stream
            .bit_rate
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| parse_tag_bps(&stream.tags));

        match codec_type {
            "video" => {
                let color_transfer = stream.color_transfer.clone();
                let hdr = color_transfer.as_deref().is_some_and(|ct| {
                    matches!(
                        ct.to_ascii_lowercase().as_str(),
                        "smpte2084" | "arib-std-b67"
                    )
                });
                let browser_native = classify_video_codec(&codec_name);
                video_streams.push(VideoStreamInfo {
                    stream_index: stream.index,
                    codec_name,
                    profile: stream.profile,
                    width: stream.width.unwrap_or(0),
                    height: stream.height.unwrap_or(0),
                    fps: parse_fps(stream.avg_frame_rate.as_deref())
                        .or_else(|| parse_fps(stream.r_frame_rate.as_deref())),
                    color_transfer,
                    hdr,
                    bitrate_bps: stream_bitrate,
                    browser_native,
                });
            }
            "audio" => {
                let browser_native = classify_audio_codec(&codec_name);
                audio_streams.push(AudioStreamInfo {
                    stream_index: stream.index,
                    codec_name,
                    language,
                    title,
                    channels: stream.channels.unwrap_or(0),
                    channel_layout: stream.channel_layout,
                    sample_rate_hz: stream
                        .sample_rate
                        .as_deref()
                        .and_then(|s| s.parse::<u32>().ok()),
                    bitrate_bps: stream_bitrate,
                    default,
                    browser_native,
                });
            }
            "subtitle" => {
                let extractable = is_text_subtitle_codec(&codec_name);
                let label = format_subtitle_label(
                    title.as_deref(),
                    language.as_deref(),
                    &codec_name,
                    SubtitleSource::Embedded,
                    stream.index,
                );
                subtitle_tracks.push(SubtitleTrackInfo {
                    id: format!("embedded-{}", stream.index),
                    source: SubtitleSource::Embedded,
                    stream_index: Some(stream.index),
                    sidecar_key: None,
                    format: codec_name,
                    language,
                    label,
                    default,
                    forced,
                    extractable,
                });
            }
            _ => {}
        }
    }

    let (_, stem) = split_dir_and_stem(key);
    for (idx, sc_key) in sidecar_keys.into_iter().enumerate() {
        let ext = extension_lower(&sc_key).unwrap_or_else(|| "vtt".to_string());
        let (language, forced, default) = parse_sidecar_attributes(&sc_key, stem, &ext);
        let id = format!("sidecar-{ext}-{idx}");
        let label = match language.as_deref() {
            Some(lang) => format!("{lang} (.{ext})"),
            None => sc_key.rsplit('/').next().unwrap_or(&sc_key).to_string(),
        };
        subtitle_tracks.push(SubtitleTrackInfo {
            id,
            source: SubtitleSource::Sidecar,
            stream_index: None,
            sidecar_key: Some(sc_key),
            format: ext,
            language,
            label,
            default,
            forced,
            extractable: true,
        });
    }

    let mut chapters = Vec::with_capacity(raw.chapters.len());
    for (idx, ch) in raw.chapters.into_iter().enumerate() {
        let start_secs = ch
            .start_time
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let end_secs = ch
            .end_time
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= start_secs)
            .unwrap_or(start_secs);
        let title = find_tag(&ch.tags, &["title", "TITLE"])
            .map(str::to_string)
            .unwrap_or_else(|| format!("Chapter {}", idx + 1));
        let id = u32::try_from(ch.id).unwrap_or(idx as u32);
        chapters.push(ChapterInfo {
            id,
            start_secs,
            end_secs,
            title,
        });
    }

    let recommendation = compute_playback_recommendation(
        key,
        &format_name,
        &video_streams,
        &audio_streams,
        transcode_enabled,
    );

    Ok(VideoTracksReport {
        bucket: bucket.to_string(),
        key: key.to_string(),
        etag: etag.to_string(),
        container: ContainerInfo {
            format_name,
            duration_secs,
            size_bytes: if object_size > 0 {
                object_size
            } else {
                probed_size
            },
            bitrate_bps,
        },
        video_streams,
        audio_streams,
        subtitle_tracks,
        chapters,
        playback_recommendation: recommendation,
    })
}

/// Evaluates whether an audio codec can be stream-copied directly into CMAF `fMP4` HLS segments.
pub fn is_fmp4_copyable_audio(codec_name: &str) -> bool {
    matches!(
        codec_name.to_ascii_lowercase().as_str(),
        "aac" | "mp3" | "opus" | "flac"
    )
}

pub fn classify_video_codec(codec_name: &str) -> BrowserNativeSupport {
    match codec_name.to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" | "vp8" | "vp9" | "av1" => BrowserNativeSupport::Native,
        "hevc" | "h265" | "hev1" | "hvc1" => BrowserNativeSupport::Conditional,
        _ => BrowserNativeSupport::Unsupported,
    }
}

pub fn classify_audio_codec(codec_name: &str) -> BrowserNativeSupport {
    match codec_name.to_ascii_lowercase().as_str() {
        "aac" | "mp3" | "opus" | "flac" | "vorbis" => BrowserNativeSupport::Native,
        _ => BrowserNativeSupport::Unsupported,
    }
}

pub fn compute_playback_recommendation(
    key: &str,
    format_name: &str,
    video_streams: &[VideoStreamInfo],
    audio_streams: &[AudioStreamInfo],
    transcode_enabled: bool,
) -> PlaybackRecommendation {
    let mut reasons = Vec::new();
    let Some(primary_video) = video_streams.first() else {
        reasons.push("Container exposes no decodable video stream.".to_string());
        return PlaybackRecommendation {
            recommended_mode: PlaybackMode::Unsupported,
            reasons,
        };
    };

    if primary_video.browser_native == BrowserNativeSupport::Unsupported {
        if transcode_enabled {
            reasons.push(format!(
                "Video codec '{}' is not browser-native; transcoding to H.264/AAC HLS is enabled.",
                primary_video.codec_name
            ));
            return PlaybackRecommendation {
                recommended_mode: PlaybackMode::HlsTranscode,
                reasons,
            };
        }
        reasons.push(format!(
            "Video codec '{}' is not browser-native and transcoding is disabled (download the file or set S3NAV_TRANSCODE_ENABLED=true).",
            primary_video.codec_name
        ));
        return PlaybackRecommendation {
            recommended_mode: PlaybackMode::Unsupported,
            reasons,
        };
    }

    if primary_video.browser_native == BrowserNativeSupport::Conditional {
        reasons.push(format!(
            "Video codec '{}' relies on Safari or hardware-accelerated Chromium support.",
            primary_video.codec_name
        ));
    }

    let ext = extension_lower(key).unwrap_or_default();
    let fmt_lower = format_name.to_ascii_lowercase();
    let is_mp4_family = (fmt_lower.contains("mp4") || fmt_lower.contains("mov"))
        && matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "");
    let is_webm = ext == "webm" && fmt_lower.contains("webm");
    let is_ogg = ext == "ogv" && fmt_lower.contains("ogg");

    let all_audio_direct = if is_mp4_family {
        audio_streams
            .iter()
            .all(|a| matches!(a.codec_name.as_str(), "aac" | "mp3" | "opus" | "flac"))
    } else if is_webm {
        audio_streams
            .iter()
            .all(|a| matches!(a.codec_name.as_str(), "opus" | "vorbis"))
    } else if is_ogg {
        audio_streams
            .iter()
            .all(|a| matches!(a.codec_name.as_str(), "vorbis" | "opus"))
    } else {
        false
    };

    let video_matches_container = if is_webm {
        matches!(primary_video.codec_name.as_str(), "vp8" | "vp9" | "av1")
    } else if is_ogg {
        matches!(primary_video.codec_name.as_str(), "theora" | "vp8" | "vp9")
    } else {
        is_mp4_family
    };

    if video_matches_container && audio_streams.len() <= 1 && all_audio_direct {
        reasons.push(format!(
            "Container '{}' with single/no direct audio stream plays natively via HTTP Range.",
            if ext.is_empty() {
                format_name
            } else {
                ext.as_str()
            }
        ));
        return PlaybackRecommendation {
            recommended_mode: PlaybackMode::Direct,
            reasons,
        };
    }

    if !video_matches_container {
        reasons.push(format!(
            "Container '{}' ({format_name}) requires CMAF HLS remuxing for broad browser MSE playback.",
            if ext.is_empty() { "unknown" } else { ext.as_str() }
        ));
    }
    if audio_streams.len() > 1 {
        reasons.push(format!(
            "File has {} audio tracks; CMAF HLS enables seamless audio track switching.",
            audio_streams.len()
        ));
    }
    if !all_audio_direct && !audio_streams.is_empty() {
        reasons.push(
            "One or more audio streams are not natively supported by direct container playback and will remux/transcode cleanly to AAC in HLS.".to_string(),
        );
    }

    PlaybackRecommendation {
        recommended_mode: PlaybackMode::HlsRemux,
        reasons,
    }
}

async fn run_ffprobe_full(
    ffprobe_path: &str,
    proxy_url: &str,
    ffmpeg_sem: &Arc<Semaphore>,
) -> Result<FfprobeFullRaw, AppError> {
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
        "-show_chapters",
        proxy_url,
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let output = timeout(FFPROBE_TRACKS_TIMEOUT, cmd.output())
        .await
        .map_err(|_| AppError::s3_timeout("ffprobe timed out inspecting video tracks."))?
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AppError::ffmpeg_unavailable(format!(
                    "Required binary '{ffprobe_path}' was not found on PATH."
                ))
            } else {
                AppError::internal(format!("Failed to invoke '{ffprobe_path}': {err}"))
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::media_unsupported(format!(
            "ffprobe failed reading container tracks: {}",
            stderr.trim()
        )));
    }

    serde_json::from_slice::<FfprobeFullRaw>(&output.stdout)
        .map_err(|err| AppError::media_unsupported(format!("Malformed ffprobe JSON output: {err}")))
}

async fn discover_sidecar_subtitles(
    s3: &Arc<S3ClientFactory>,
    navigation: &Arc<NavigationService>,
    profile: &EffectiveProfile,
    bucket: &str,
    video_key: &str,
) -> Vec<String> {
    let (dir, stem) = split_dir_and_stem(video_key);
    if stem.is_empty() {
        return Vec::new();
    }

    if let Some(snapshot) = navigation.get_cached_snapshot(profile, bucket, dir).await {
        let mut hits: Vec<String> = snapshot
            .items
            .iter()
            .filter(|item| is_matching_sidecar_key(&item.key, dir, stem))
            .map(|item| item.key.clone())
            .collect();
        hits.sort();
        hits.dedup();
        return hits;
    }

    let Ok(client) = s3.get_or_build(profile).await else {
        return Vec::new();
    };
    let search_prefix = format!("{dir}{stem}.");
    let Ok(out) = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(&search_prefix)
        .max_keys(100)
        .send()
        .await
    else {
        return Vec::new();
    };

    let mut hits: Vec<String> = out
        .contents()
        .iter()
        .filter_map(|obj| obj.key())
        .filter(|k| is_matching_sidecar_key(k, dir, stem))
        .map(str::to_string)
        .collect();
    hits.sort();
    hits.dedup();
    hits
}

fn split_dir_and_stem(key: &str) -> (&str, &str) {
    let (dir, basename) = match key.rfind('/') {
        Some(pos) => (&key[..=pos], &key[pos + 1..]),
        None => ("", key),
    };
    let stem = match basename.rsplit_once('.') {
        Some((s, _)) if !s.is_empty() => s,
        _ => basename,
    };
    (dir, stem)
}

fn is_matching_sidecar_key(candidate: &str, dir: &str, stem: &str) -> bool {
    let Some(rel) = candidate.strip_prefix(dir) else {
        return false;
    };
    if rel.contains('/') {
        return false;
    }
    let Some(after_stem) = rel.strip_prefix(stem) else {
        return false;
    };
    if !after_stem.starts_with('.') {
        return false;
    }
    matches!(extension_lower(rel).as_deref(), Some("vtt") | Some("srt"))
}

fn parse_sidecar_attributes(key: &str, stem: &str, ext: &str) -> (Option<String>, bool, bool) {
    let basename = key.rsplit('/').next().unwrap_or(key);
    let trimmed = basename
        .strip_prefix(stem)
        .unwrap_or(basename)
        .strip_prefix('.')
        .unwrap_or("");
    let middle = trimmed
        .strip_suffix(&format!(".{ext}"))
        .or_else(|| trimmed.rfind('.').map(|idx| &trimmed[..idx]))
        .unwrap_or("");

    let mut forced = false;
    let mut default = false;
    let mut lang: Option<String> = None;

    for token in middle.split('.').filter(|s| !s.is_empty()) {
        let lower = token.to_ascii_lowercase();
        if lower == "forced" {
            forced = true;
        } else if lower == "default" {
            default = true;
        } else if matches!(lower.as_str(), "sdh" | "cc" | "hi") {
            // Skip descriptive accessibility markers when extracting language code.
        } else if (2..=12).contains(&token.len())
            && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            lang = Some(token.to_string());
        }
    }

    (lang, forced, default)
}

fn is_text_subtitle_codec(codec_name: &str) -> bool {
    matches!(
        codec_name.to_ascii_lowercase().as_str(),
        "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text" | "tx3g"
    )
}

fn format_subtitle_label(
    title: Option<&str>,
    language: Option<&str>,
    format: &str,
    source: SubtitleSource,
    stream_index: u32,
) -> String {
    match (title, language) {
        (Some(t), Some(l)) if !t.eq_ignore_ascii_case(l) => format!("{t} ({l})"),
        (Some(t), _) => t.to_string(),
        (None, Some(l)) => format!("{l} ({format})"),
        (None, None) => match source {
            SubtitleSource::Embedded => format!("Track #{stream_index} ({format})"),
            SubtitleSource::Sidecar => format!("Subtitles (.{format})"),
        },
    }
}

fn find_tag<'a>(tags: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(v) = tags.get(*k)
            && !v.trim().is_empty()
        {
            return Some(v.trim());
        }
    }
    None
}

fn parse_tag_bps(tags: &BTreeMap<String, String>) -> Option<u64> {
    find_tag(tags, &["BPS", "bps", "BPS-eng"]).and_then(|s| s.parse::<u64>().ok())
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
