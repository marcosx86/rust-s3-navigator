use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::{AppError, ErrorCode};
use crate::media::cache::compute_cache_hash;
use crate::media::range_proxy::RangeProxyLease;
use crate::streaming::tracks::{PlaybackMode, VideoTracksReport, is_fmp4_copyable_audio};

const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const READINESS_TIMEOUT: Duration = Duration::from_secs(20);
const REAPER_INTERVAL: Duration = Duration::from_secs(30);

/// Requested HLS packaging mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HlsSessionMode {
    #[default]
    Auto,
    Remux,
    Transcode,
}

impl HlsSessionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Remux => "remux",
            Self::Transcode => "transcode",
        }
    }
}

/// Target quality tier for HLS packaging (non-`original` tiers require `transcode_enabled = true`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum HlsQuality {
    #[default]
    Original,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "480p")]
    P480,
}

impl HlsQuality {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
        }
    }

    const fn target_height(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
        }
    }
}

/// Lifecycle status of an on-the-fly HLS session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HlsSessionStatus {
    Building,
    Ready,
    Completed,
    Failed,
}

/// Request payload for `POST .../video/hls/sessions`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateHlsSessionRequest {
    pub key: String,
    #[serde(default)]
    pub mode: HlsSessionMode,
    #[serde(default)]
    pub quality: HlsQuality,
    #[serde(default)]
    pub audio_stream_indexes: Option<Vec<u32>>,
}

/// Audio track exposed via `#EXT-X-MEDIA:TYPE=AUDIO` inside `master.m3u8`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HlsAudioTrackSummary {
    pub stream_index: u32,
    pub rendition: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub label: String,
    pub codec_name: String,
    pub transcoded_to_aac: bool,
    pub default: bool,
}

/// Video rendition summary returned in [`HlsSessionResponse`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HlsVideoRenditionSummary {
    pub rendition: String,
    pub quality: HlsQuality,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub codec_name: String,
    pub transcoded: bool,
}

/// Session descriptor returned when creating or reusing an HLS packaging session.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HlsSessionResponse {
    pub session_id: String,
    pub master_playlist_url: String,
    pub mode: PlaybackMode,
    pub status: HlsSessionStatus,
    pub audio_tracks: Vec<HlsAudioTrackSummary>,
    pub video_renditions: Vec<HlsVideoRenditionSummary>,
}

struct SessionRecord {
    session_id: String,
    dedup_key: String,
    dir: PathBuf,
    mode: PlaybackMode,
    status: Mutex<HlsSessionStatus>,
    error_message: Mutex<Option<String>>,
    last_accessed: Mutex<Instant>,
    audio_tracks: Vec<HlsAudioTrackSummary>,
    video_renditions: Vec<HlsVideoRenditionSummary>,
    cancel_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl SessionRecord {
    fn touch(&self) {
        if let Ok(mut guard) = self.last_accessed.lock() {
            *guard = Instant::now();
        }
    }

    fn status(&self) -> HlsSessionStatus {
        self.status
            .lock()
            .map(|g| *g)
            .unwrap_or(HlsSessionStatus::Failed)
    }

    fn to_response(&self) -> HlsSessionResponse {
        HlsSessionResponse {
            session_id: self.session_id.clone(),
            master_playlist_url: format!("/api/v1/video/hls/{}/master.m3u8", self.session_id),
            mode: self.mode,
            status: self.status(),
            audio_tracks: self.audio_tracks.clone(),
            video_renditions: self.video_renditions.clone(),
        }
    }
}

/// Manages bounded CMAF/`fMP4` HLS remux and opt-in transcode sessions.
#[derive(Clone)]
pub struct HlsSessionManager {
    remux_dir: PathBuf,
    ffmpeg_path: String,
    ffmpeg_sem: Arc<Semaphore>,
    transcode_enabled: bool,
    remux_cache_max_bytes: u64,
    remux_session_ttl: Duration,
    sessions: Arc<DashMap<String, Arc<SessionRecord>>>,
    dedup_index: Arc<DashMap<String, String>>,
    reaper_shutdown: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl std::fmt::Debug for HlsSessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsSessionManager")
            .field("remux_dir", &self.remux_dir)
            .field("transcode_enabled", &self.transcode_enabled)
            .finish_non_exhaustive()
    }
}

impl Drop for HlsSessionManager {
    fn drop(&mut self) {
        if Arc::strong_count(&self.reaper_shutdown) <= 1
            && let Ok(mut guard) = self.reaper_shutdown.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
    }
}

impl HlsSessionManager {
    pub fn new(
        cache_dir: &Path,
        ffmpeg_path: String,
        ffmpeg_sem: Arc<Semaphore>,
        transcode_enabled: bool,
        remux_cache_max_mb: u64,
        remux_session_ttl_secs: u64,
    ) -> Self {
        Self {
            remux_dir: cache_dir.join("remux"),
            ffmpeg_path,
            ffmpeg_sem,
            transcode_enabled,
            remux_cache_max_bytes: remux_cache_max_mb.saturating_mul(1024 * 1024),
            remux_session_ttl: Duration::from_secs(remux_session_ttl_secs.max(10)),
            sessions: Arc::new(DashMap::new()),
            dedup_index: Arc::new(DashMap::new()),
            reaper_shutdown: Arc::new(Mutex::new(None)),
        }
    }

    pub fn remux_dir(&self) -> &Path {
        &self.remux_dir
    }

    /// Spawns a background task every `30s` evicting idle sessions and enforcing `remux_cache_max_mb`.
    pub fn start_reaper(&self) {
        let Ok(mut guard) = self.reaper_shutdown.lock() else {
            return;
        };
        if guard.is_some() {
            return;
        }
        let (tx, mut rx) = oneshot::channel::<()>();
        *guard = Some(tx);
        drop(guard);

        let mgr = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(REAPER_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        mgr.reap_once().await;
                    }
                    _ = &mut rx => break,
                }
            }
        });
    }

    /// Creates or reuses a deduplicated HLS v7 (`fMP4`/CMAF) packaging session.
    pub async fn create_or_reuse_session(
        &self,
        profile_id: &str,
        bucket: &str,
        effective_key: &str,
        tracks: &VideoTracksReport,
        req: &CreateHlsSessionRequest,
        lease_factory: impl AsyncFnOnce() -> Result<RangeProxyLease, AppError>,
    ) -> Result<(StatusCode, HlsSessionResponse), AppError> {
        let resolved_mode = self.resolve_playback_mode(req, tracks)?;

        let video_stream = tracks.video_streams.first().ok_or_else(|| {
            AppError::media_unsupported(
                "Cannot start HLS session: object contains no video stream.",
            )
        })?;

        let selected_audio = select_audio_streams(tracks, req.audio_stream_indexes.as_deref())?;
        let audio_indexes_key: String = selected_audio
            .iter()
            .map(|a| a.stream_index.to_string())
            .collect::<Vec<_>>()
            .join(",");

        let dedup_key = compute_cache_hash(&[
            profile_id,
            bucket,
            effective_key,
            &tracks.etag,
            match resolved_mode {
                PlaybackMode::HlsTranscode => "transcode",
                _ => "remux",
            },
            req.quality.as_str(),
            &audio_indexes_key,
        ]);

        // Reuse active identical session if healthy and still present on disk.
        if let Some(existing_id) = self.dedup_index.get(&dedup_key).map(|r| r.value().clone())
            && let Some(rec) = self.sessions.get(&existing_id).map(|r| r.value().clone())
            && rec.status() != HlsSessionStatus::Failed
            && rec.dir.join("master.m3u8").exists()
        {
            rec.touch();
            return Ok((StatusCode::OK, rec.to_response()));
        }

        let permit = self
            .ffmpeg_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AppError::internal("FFmpeg semaphore closed."))?;
        let lease = lease_factory().await?;

        let session_id = Uuid::new_v4().simple().to_string();
        let session_dir = self.remux_dir.join(&session_id);
        prepare_session_dirs(&session_dir, selected_audio.len()).await?;

        let is_transcode = resolved_mode == PlaybackMode::HlsTranscode;
        let audio_summaries: Vec<HlsAudioTrackSummary> = selected_audio
            .iter()
            .enumerate()
            .map(|(idx, a)| {
                let copyable = !is_transcode && is_fmp4_copyable_audio(&a.codec_name);
                let label = format_audio_label(a, idx);
                HlsAudioTrackSummary {
                    stream_index: a.stream_index,
                    rendition: format!("a{idx}"),
                    language: a.language.clone(),
                    label,
                    codec_name: if copyable {
                        a.codec_name.clone()
                    } else {
                        "aac".to_string()
                    },
                    transcoded_to_aac: !copyable,
                    default: idx == 0,
                }
            })
            .collect();

        let (out_w, out_h) = compute_output_dimensions(
            video_stream.width,
            video_stream.height,
            req.quality.target_height(),
        );
        let video_renditions = vec![HlsVideoRenditionSummary {
            rendition: "v0".to_string(),
            quality: req.quality,
            width: out_w,
            height: out_h,
            codec_name: if is_transcode {
                "h264".to_string()
            } else {
                video_stream.codec_name.clone()
            },
            transcoded: is_transcode,
        }];

        let ffmpeg_args = build_ffmpeg_hls_args(
            lease.url(),
            &session_dir,
            video_stream.stream_index,
            is_transcode,
            req.quality,
            &selected_audio,
            &audio_summaries,
        );

        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let record = Arc::new(SessionRecord {
            session_id: session_id.clone(),
            dedup_key: dedup_key.clone(),
            dir: session_dir.clone(),
            mode: resolved_mode,
            status: Mutex::new(HlsSessionStatus::Building),
            error_message: Mutex::new(None),
            last_accessed: Mutex::new(Instant::now()),
            audio_tracks: audio_summaries,
            video_renditions,
            cancel_tx: Mutex::new(Some(cancel_tx)),
        });

        self.sessions.insert(session_id.clone(), record.clone());
        self.dedup_index.insert(dedup_key, session_id.clone());

        let ffmpeg_path = self.ffmpeg_path.clone();
        let rec_clone = record.clone();
        tokio::spawn(async move {
            run_ffmpeg_session_task(
                ffmpeg_path,
                ffmpeg_args,
                rec_clone,
                cancel_rx,
                lease,
                permit,
            )
            .await;
        });

        if let Err(err) = self.wait_until_session_ready(&record).await {
            let _ = self.delete_session(&session_id).await;
            return Err(err);
        }

        record.touch();
        Ok((StatusCode::CREATED, record.to_response()))
    }

    /// Serves rewritten `master.m3u8` for a live HLS session.
    pub async fn get_master_playlist(&self, session_id: &str) -> Result<Response, AppError> {
        let rec = self.lookup_valid_session(session_id)?;
        rec.touch();

        let master_path = rec.dir.join("master.m3u8");
        let raw = tokio::fs::read_to_string(&master_path).await.map_err(|_| {
            AppError::s3_not_found(
                format!("hls:{session_id}:master.m3u8"),
                "HLS master playlist not found.",
            )
        })?;
        let rewritten = rewrite_master_playlist_audio_labels(&raw, &rec.audio_tracks);

        Ok(hls_bytes_response(
            Bytes::from(rewritten.into_bytes()),
            "application/vnd.apple.mpegurl",
            "no-cache",
        ))
    }

    /// Serves a rendition playlist (`playlist.m3u8`), CMAF init MP4 (`init*.mp4`), or segment (`seg_*.m4s`).
    pub async fn get_rendition_file(
        &self,
        session_id: &str,
        rendition: &str,
        file: &str,
    ) -> Result<Response, AppError> {
        let rec = self.lookup_valid_session(session_id)?;
        if !is_safe_rendition_name(rendition) || !is_safe_hls_filename(file) {
            return Err(AppError::validation(
                "Invalid HLS rendition or segment filename.",
            ));
        }
        rec.touch();

        let path = rec.dir.join(rendition).join(file);
        let bytes = tokio::fs::read(&path).await.map_err(|_| {
            AppError::s3_not_found(
                format!("hls:{session_id}:{rendition}/{file}"),
                format!("HLS asset '{rendition}/{file}' not found."),
            )
        })?;

        let (content_type, cache_ctrl) = if file.ends_with(".m3u8") {
            let ct = "application/vnd.apple.mpegurl";
            let cc = if rec.status() == HlsSessionStatus::Completed {
                "private, max-age=3600"
            } else {
                "no-cache"
            };
            (ct, cc)
        } else if file.ends_with(".mp4") {
            ("video/mp4", "private, max-age=3600")
        } else {
            ("video/iso.segment", "private, max-age=3600")
        };

        Ok(hls_bytes_response(
            Bytes::from(bytes),
            content_type,
            cache_ctrl,
        ))
    }

    /// Terminates active FFmpeg process (if running) and deletes `<cache_dir>/remux/{session_id}`.
    pub async fn delete_session(&self, session_id: &str) -> Result<(), AppError> {
        if !is_safe_session_id(session_id) {
            return Err(AppError::validation("Invalid HLS session identifier."));
        }

        let removed = self.sessions.remove(session_id).map(|(_, rec)| rec);
        let dir_path = self.remux_dir.join(session_id);

        if let Some(rec) = removed {
            self.dedup_index
                .remove_if(&rec.dedup_key, |_, sid| sid == session_id);
            if let Ok(mut guard) = rec.cancel_tx.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(());
            }
            let _ = tokio::fs::remove_dir_all(&rec.dir).await;
            return Ok(());
        }

        if dir_path.exists() {
            let _ = tokio::fs::remove_dir_all(&dir_path).await;
            return Ok(());
        }

        Err(AppError::s3_not_found(
            format!("hls:{session_id}"),
            format!("HLS session '{session_id}' was not found."),
        ))
    }

    /// Reaps idle/expired sessions and enforces `remux_cache_max_mb` disk quota.
    pub async fn reap_once(&self) {
        let now = Instant::now();
        let mut expired_ids = Vec::new();
        for entry in self.sessions.iter() {
            let rec = entry.value();
            let idle = rec
                .last_accessed
                .lock()
                .map(|t| now.duration_since(*t))
                .unwrap_or_default();
            if idle > self.remux_session_ttl {
                expired_ids.push(rec.session_id.clone());
            }
        }
        for sid in expired_ids {
            let _ = self.delete_session(&sid).await;
        }

        if self.remux_cache_max_bytes == 0 || !self.remux_dir.exists() {
            return;
        }

        let dir_stats = tokio::task::spawn_blocking({
            let root = self.remux_dir.clone();
            move || collect_session_dir_sizes(&root)
        })
        .await
        .unwrap_or_default();

        let mut total_bytes: u64 = dir_stats.iter().map(|(_, s, _)| *s).sum();
        if total_bytes <= self.remux_cache_max_bytes {
            return;
        }

        let mut entries: Vec<(String, u64, SystemTime)> = dir_stats
            .into_iter()
            .map(|(sid, bytes, fs_mtime)| {
                let last_touch = self
                    .sessions
                    .get(&sid)
                    .and_then(|rec| {
                        rec.last_accessed.lock().ok().map(|t| {
                            SystemTime::now()
                                .checked_sub(t.elapsed())
                                .unwrap_or(fs_mtime)
                        })
                    })
                    .unwrap_or(fs_mtime);
                (sid, bytes, last_touch)
            })
            .collect();

        entries.sort_by_key(|(_, _, t)| *t);

        let target = (self.remux_cache_max_bytes.saturating_mul(9)) / 10;
        for (sid, bytes, _) in entries {
            if total_bytes <= target {
                break;
            }
            if self.delete_session(&sid).await.is_ok() {
                total_bytes = total_bytes.saturating_sub(bytes);
            }
        }
    }

    fn resolve_playback_mode(
        &self,
        req: &CreateHlsSessionRequest,
        tracks: &VideoTracksReport,
    ) -> Result<PlaybackMode, AppError> {
        let wants_transcode =
            req.mode == HlsSessionMode::Transcode || req.quality != HlsQuality::Original;
        if wants_transcode && !self.transcode_enabled {
            return Err(AppError::new(
                StatusCode::FORBIDDEN,
                ErrorCode::MediaUnsupported,
                "Video transcoding is disabled (set S3NAV_TRANSCODE_ENABLED=true to enable).",
            ));
        }

        match req.mode {
            HlsSessionMode::Transcode => Ok(PlaybackMode::HlsTranscode),
            HlsSessionMode::Remux => {
                if tracks.playback_recommendation.recommended_mode == PlaybackMode::Unsupported {
                    return Err(AppError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        ErrorCode::MediaUnsupported,
                        "Video codec is unsupported for browser MSE remuxing; enable transcoding to play via HLS.",
                    ));
                }
                Ok(PlaybackMode::HlsRemux)
            }
            HlsSessionMode::Auto => match tracks.playback_recommendation.recommended_mode {
                PlaybackMode::HlsTranscode if self.transcode_enabled => {
                    Ok(PlaybackMode::HlsTranscode)
                }
                PlaybackMode::Unsupported | PlaybackMode::HlsTranscode => Err(AppError::new(
                    StatusCode::FORBIDDEN,
                    ErrorCode::MediaUnsupported,
                    tracks
                        .playback_recommendation
                        .reasons
                        .join(" ")
                        .trim()
                        .to_string(),
                )),
                PlaybackMode::Direct | PlaybackMode::HlsRemux => {
                    if req.quality != HlsQuality::Original {
                        Ok(PlaybackMode::HlsTranscode)
                    } else {
                        Ok(PlaybackMode::HlsRemux)
                    }
                }
            },
        }
    }

    fn lookup_valid_session(&self, session_id: &str) -> Result<Arc<SessionRecord>, AppError> {
        if !is_safe_session_id(session_id) {
            return Err(AppError::validation("Invalid HLS session identifier."));
        }
        self.sessions
            .get(session_id)
            .map(|r| r.value().clone())
            .ok_or_else(|| {
                AppError::s3_not_found(
                    format!("hls:{session_id}"),
                    format!("HLS session '{session_id}' was not found or expired."),
                )
            })
    }

    async fn wait_until_session_ready(&self, rec: &Arc<SessionRecord>) -> Result<(), AppError> {
        let start = Instant::now();
        let master = rec.dir.join("master.m3u8");
        let v0_pl = rec.dir.join("v0").join("playlist.m3u8");

        loop {
            match rec.status() {
                HlsSessionStatus::Failed => {
                    let msg = rec
                        .error_message
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_else(|| "FFmpeg failed preparing HLS session.".to_string());
                    return Err(AppError::media_unsupported(msg));
                }
                HlsSessionStatus::Completed => {
                    if master.exists() && v0_pl.exists() {
                        return Ok(());
                    }
                }
                HlsSessionStatus::Ready => return Ok(()),
                HlsSessionStatus::Building => {
                    if master.exists()
                        && let Ok(pl_text) = tokio::fs::read_to_string(&v0_pl).await
                        && pl_text.contains(".m4s")
                    {
                        if let Ok(mut st) = rec.status.lock()
                            && *st == HlsSessionStatus::Building
                        {
                            *st = HlsSessionStatus::Ready;
                        }
                        return Ok(());
                    }
                }
            }

            if start.elapsed() >= READINESS_TIMEOUT {
                return Err(AppError::s3_timeout(
                    "Timed out waiting for HLS segments to become ready.",
                ));
            }
            tokio::time::sleep(READINESS_POLL_INTERVAL).await;
        }
    }
}

fn select_audio_streams(
    tracks: &VideoTracksReport,
    requested: Option<&[u32]>,
) -> Result<Vec<crate::streaming::tracks::AudioStreamInfo>, AppError> {
    let Some(indexes) = requested else {
        return Ok(tracks.audio_streams.clone());
    };
    if indexes.is_empty() {
        return Ok(Vec::new());
    }

    let mut chosen = Vec::with_capacity(indexes.len());
    for &idx in indexes {
        let found = tracks
            .audio_streams
            .iter()
            .find(|a| a.stream_index == idx)
            .cloned()
            .ok_or_else(|| {
                AppError::validation(format!(
                    "Requested audio_stream_index {idx} does not exist on object."
                ))
            })?;
        chosen.push(found);
    }
    Ok(chosen)
}

async fn prepare_session_dirs(session_dir: &Path, audio_count: usize) -> Result<(), AppError> {
    tokio::fs::create_dir_all(session_dir.join("v0"))
        .await
        .map_err(|err| {
            AppError::internal(format!("Failed creating HLS session directory: {err}"))
        })?;
    for idx in 0..audio_count {
        tokio::fs::create_dir_all(session_dir.join(format!("a{idx}")))
            .await
            .map_err(|err| {
                AppError::internal(format!(
                    "Failed creating HLS audio rendition directory: {err}"
                ))
            })?;
    }
    Ok(())
}

fn build_ffmpeg_hls_args(
    proxy_url: &str,
    session_dir: &Path,
    video_stream_idx: u32,
    is_transcode: bool,
    quality: HlsQuality,
    audio_streams: &[crate::streaming::tracks::AudioStreamInfo],
    audio_summaries: &[HlsAudioTrackSummary],
) -> Vec<String> {
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-seekable".to_string(),
        "1".to_string(),
        "-i".to_string(),
        proxy_url.to_string(),
        "-map".to_string(),
        format!("0:{video_stream_idx}"),
    ];

    for a in audio_streams {
        args.push("-map".to_string());
        args.push(format!("0:{}", a.stream_index));
    }

    if is_transcode {
        args.extend([
            "-c:v".to_string(),
            "libx264".to_string(),
            "-preset".to_string(),
            "veryfast".to_string(),
            "-crf".to_string(),
            "23".to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
            "-g".to_string(),
            "60".to_string(),
            "-sc_threshold".to_string(),
            "0".to_string(),
        ]);
        if let Some(h) = quality.target_height() {
            args.push("-vf".to_string());
            args.push(format!("scale=-2:'min({h},ih)'"));
        }
    } else {
        args.push("-c:v".to_string());
        args.push("copy".to_string());
    }

    for (idx, sum) in audio_summaries.iter().enumerate() {
        if sum.transcoded_to_aac {
            args.extend([
                format!("-c:a:{idx}"),
                "aac".to_string(),
                format!("-b:a:{idx}"),
                "192k".to_string(),
                format!("-ac:a:{idx}"),
                "2".to_string(),
            ]);
        } else {
            args.extend([format!("-c:a:{idx}"), "copy".to_string()]);
        }
    }

    let mut var_map_parts = if audio_summaries.is_empty() {
        vec!["v:0,name:v0".to_string()]
    } else {
        vec!["v:0,agroup:audio,name:v0".to_string()]
    };
    for (idx, sum) in audio_summaries.iter().enumerate() {
        let mut entry = format!("a:{idx},agroup:audio,name:a{idx}");
        if let Some(ref lang) = sum.language
            && !lang.is_empty()
            && lang
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            entry.push_str(&format!(",language:{lang}"));
        }
        entry.push_str(if idx == 0 {
            ",default:yes"
        } else {
            ",default:no"
        });
        var_map_parts.push(entry);
    }

    let seg_pattern = session_dir
        .join("%v")
        .join("seg_%05d.m4s")
        .to_string_lossy()
        .into_owned();
    let playlist_pattern = session_dir
        .join("%v")
        .join("playlist.m3u8")
        .to_string_lossy()
        .into_owned();

    args.extend([
        "-f".to_string(),
        "hls".to_string(),
        "-hls_time".to_string(),
        "4".to_string(),
        "-hls_list_size".to_string(),
        "0".to_string(),
        "-hls_playlist_type".to_string(),
        "event".to_string(),
        "-hls_segment_type".to_string(),
        "fmp4".to_string(),
        "-hls_flags".to_string(),
        "independent_segments+temp_file".to_string(),
        "-hls_fmp4_init_filename".to_string(),
        "init.mp4".to_string(),
        "-hls_segment_filename".to_string(),
        seg_pattern,
        "-master_pl_name".to_string(),
        "master.m3u8".to_string(),
        "-var_stream_map".to_string(),
        var_map_parts.join(" "),
        playlist_pattern,
    ]);

    args
}

async fn run_ffmpeg_session_task(
    ffmpeg_path: String,
    args: Vec<String>,
    rec: Arc<SessionRecord>,
    mut cancel_rx: oneshot::Receiver<()>,
    _lease: RangeProxyLease,
    _permit: OwnedSemaphorePermit,
) {
    let mut cmd = Command::new(&ffmpeg_path);
    cmd.args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let msg = if err.kind() == std::io::ErrorKind::NotFound {
                format!("Required binary '{ffmpeg_path}' was not found on PATH.")
            } else {
                format!("Failed spawning ffmpeg for HLS: {err}")
            };
            mark_session_failed(&rec, msg);
            return;
        }
    };

    tokio::select! {
        wait_res = child.wait() => {
            match wait_res {
                Ok(exit) if exit.success() => {
                    if let Ok(mut st) = rec.status.lock() {
                        *st = HlsSessionStatus::Completed;
                    }
                }
                Ok(exit) => {
                    let stderr_text = read_child_stderr(&mut child).await;
                    mark_session_failed(
                        &rec,
                        format!("ffmpeg exited with status {exit}: {stderr_text}"),
                    );
                }
                Err(err) => {
                    mark_session_failed(&rec, format!("ffmpeg wait failed: {err}"));
                }
            }
        }
        _ = &mut cancel_rx => {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

fn mark_session_failed(rec: &SessionRecord, message: String) {
    if let Ok(mut err) = rec.error_message.lock() {
        *err = Some(message);
    }
    if let Ok(mut st) = rec.status.lock() {
        *st = HlsSessionStatus::Failed;
    }
}

async fn read_child_stderr(child: &mut tokio::process::Child) -> String {
    use tokio::io::AsyncReadExt;
    let Some(mut stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = stderr.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).trim().to_string()
}

fn format_audio_label(a: &crate::streaming::tracks::AudioStreamInfo, idx: usize) -> String {
    let mut base = a
        .title
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| a.language.clone())
        .unwrap_or_else(|| format!("Audio {}", idx + 1));
    if let Some(ref lang) = a.language
        && !base
            .to_ascii_lowercase()
            .contains(&lang.to_ascii_lowercase())
    {
        base = format!("{base} ({lang})");
    }
    format!(
        "{base} · {}ch {}",
        a.channels.max(1),
        a.codec_name.to_ascii_uppercase()
    )
}

fn compute_output_dimensions(
    src_w: u32,
    src_h: u32,
    cap_h: Option<u32>,
) -> (Option<u32>, Option<u32>) {
    if src_w == 0 || src_h == 0 {
        return (None, cap_h);
    }
    let Some(target_h) = cap_h else {
        return (Some(src_w), Some(src_h));
    };
    if src_h <= target_h {
        return (Some(src_w), Some(src_h));
    }
    let mut scaled_w = ((u64::from(src_w) * u64::from(target_h)) / u64::from(src_h)) as u32;
    if !scaled_w.is_multiple_of(2) {
        scaled_w = scaled_w.saturating_sub(1).max(2);
    }
    (Some(scaled_w), Some(target_h))
}

fn rewrite_master_playlist_audio_labels(
    raw: &str,
    audio_tracks: &[HlsAudioTrackSummary],
) -> String {
    if audio_tracks.is_empty() {
        return raw.to_string();
    }
    let uri_to_label: HashMap<String, String> = audio_tracks
        .iter()
        .map(|a| {
            let safe_label = a.label.replace(['"', '\r', '\n'], "");
            (format!("{}/playlist.m3u8", a.rendition), safe_label)
        })
        .collect();

    let mut out = String::with_capacity(raw.len() + 64);
    for line in raw.lines() {
        if line.starts_with("#EXT-X-MEDIA:")
            && let Some(new_name) = find_uri_label(line, &uri_to_label)
        {
            out.push_str(&replace_m3u8_attr(line, "NAME", &new_name));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn find_uri_label(line: &str, map: &HashMap<String, String>) -> Option<String> {
    let uri_idx = line.find("URI=\"")?;
    let rest = &line[uri_idx + 5..];
    let end_idx = rest.find('"')?;
    let uri = &rest[..end_idx];
    map.get(uri).cloned()
}

fn replace_m3u8_attr(line: &str, attr_key: &str, new_val: &str) -> String {
    let pat = format!("{attr_key}=\"");
    let Some(pos) = line.find(&pat) else {
        return line.to_string();
    };
    let val_start = pos + pat.len();
    let Some(rel_end) = line[val_start..].find('"') else {
        return line.to_string();
    };
    let mut out = String::with_capacity(line.len() + new_val.len());
    out.push_str(&line[..val_start]);
    out.push_str(new_val);
    out.push_str(&line[val_start + rel_end..]);
    out
}

fn hls_bytes_response(bytes: Bytes, content_type: &str, cache_ctrl: &str) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(val) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, val);
    }
    if let Ok(val) = HeaderValue::from_str(cache_ctrl) {
        headers.insert(header::CACHE_CONTROL, val);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(val) = HeaderValue::from_str(&bytes.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    (StatusCode::OK, headers, Body::from(bytes)).into_response()
}

fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_safe_rendition_name(name: &str) -> bool {
    if name == "v0" {
        return true;
    }
    name.strip_prefix('a')
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn is_safe_hls_filename(file: &str) -> bool {
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.contains("..") {
        return false;
    }
    if file == "playlist.m3u8" || file == "init.mp4" {
        return true;
    }
    if let Some(mid) = file
        .strip_prefix("init_")
        .and_then(|s| s.strip_suffix(".mp4"))
    {
        return !mid.is_empty() && mid.chars().all(|c| c.is_ascii_digit());
    }
    if let Some(mid) = file
        .strip_prefix("seg_")
        .and_then(|s| s.strip_suffix(".m4s"))
    {
        return !mid.is_empty() && mid.chars().all(|c| c.is_ascii_digit());
    }
    false
}

fn collect_session_dir_sizes(root: &Path) -> Vec<(String, u64, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Some(sid) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let total = dir_byte_size(&path);
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        out.push((sid, total, mtime));
    }
    out
}

fn dir_byte_size(root: &Path) -> u64 {
    let mut sum = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                sum = sum.saturating_add(meta.len());
            }
        }
    }
    sum
}
