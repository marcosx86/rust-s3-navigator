use std::path::Path;
use std::time::Duration;

use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::timeout;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::config::LogFormat;

/// Output from probing an external media tool (`ffmpeg` / `ffprobe`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BinaryProbeStatus {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Response returned by `GET /healthz`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

/// Response returned by `GET /readyz`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReadyResponse {
    pub status: String,
    pub ffmpeg: bool,
    pub ffprobe: bool,
    pub cache_dir_writable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffprobe_version: Option<String>,
    pub version: String,
}

/// Runtime capabilities exposed by `GET /api/v1/system/capabilities` for UI feature gating.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SystemCapabilitiesResponse {
    pub version: String,
    pub transcode_enabled: bool,
    pub ffmpeg_available: bool,
    pub ffprobe_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffprobe_version: Option<String>,
    pub max_image_thumb_bytes: u64,
    pub index_max_entries: usize,
    pub default_profile_id: Option<String>,
    pub config_path: String,
    pub config_writable: bool,
}

/// Initializes structured tracing with the configured filter and format (`pretty` or `json`).
pub fn init_tracing(log_level: &str, log_format: LogFormat) {
    let filter = EnvFilter::try_new(log_level).unwrap_or_else(|_| EnvFilter::new("info"));
    let registry = tracing_subscriber::registry().with(filter);

    match log_format {
        LogFormat::Pretty => {
            let _ = registry.with(fmt::layer().with_target(true)).try_init();
        }
        LogFormat::Json => {
            let _ = registry
                .with(fmt::layer().json().with_current_span(false))
                .try_init();
        }
    }
}

/// Probes an external binary by running `<bin> -version` with a short timeout.
pub async fn probe_binary(bin: &str) -> BinaryProbeStatus {
    let fut = Command::new(bin).arg("-version").output();
    match timeout(Duration::from_secs(3), fut).await {
        Ok(Ok(output)) if output.status.success() => {
            let first_line = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            BinaryProbeStatus {
                available: true,
                version: first_line,
            }
        }
        _ => BinaryProbeStatus {
            available: false,
            version: None,
        },
    }
}

/// Checks whether the configured cache directory exists (or can be created) and accepts writes.
pub fn check_cache_dir_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".readyz-probe-{}", Uuid::new_v4()));
    if std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
        .is_ok()
    {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

/// Fast liveness probe (`GET /healthz`).
#[utoipa::path(
    get,
    path = "/healthz",
    tag = "system",
    responses(
        (status = 200, description = "Service is alive", body = HealthResponse)
    )
)]
pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

/// Readiness probe (`GET /readyz`) verifying cache writability and `ffmpeg`/`ffprobe` binaries.
#[utoipa::path(
    get,
    path = "/readyz",
    tag = "system",
    responses(
        (status = 200, description = "Service is ready", body = ReadyResponse),
        (status = 503, description = "Service is degraded", body = ReadyResponse)
    )
)]
pub async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    let media = &state.config.global().media;
    let cache_dir = state.config.global().cache.dir.clone();

    let (ffmpeg, ffprobe, cache_ok) = tokio::join!(
        probe_binary(&media.ffmpeg_path),
        probe_binary(&media.ffprobe_path),
        tokio::task::spawn_blocking(move || check_cache_dir_writable(&cache_dir))
    );
    let cache_dir_writable = cache_ok.unwrap_or(false);
    let all_ok = ffmpeg.available && ffprobe.available && cache_dir_writable;

    let body = ReadyResponse {
        status: if all_ok { "ready" } else { "degraded" }.to_string(),
        ffmpeg: ffmpeg.available,
        ffprobe: ffprobe.available,
        cache_dir_writable,
        ffmpeg_version: ffmpeg.version,
        ffprobe_version: ffprobe.version,
        version: env!("CARGO_PKG_VERSION").to_string(),
    };

    let status = if all_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body))
}

/// Runtime capabilities and configured thresholds (`GET /api/v1/system/capabilities`).
#[utoipa::path(
    get,
    path = "/api/v1/system/capabilities",
    tag = "system",
    responses(
        (status = 200, description = "Runtime capabilities", body = SystemCapabilitiesResponse)
    )
)]
pub async fn system_capabilities(
    State(state): State<AppState>,
) -> Json<SystemCapabilitiesResponse> {
    let global = state.config.global();
    let (ffmpeg, ffprobe, default_profile_id) = tokio::join!(
        probe_binary(&global.media.ffmpeg_path),
        probe_binary(&global.media.ffprobe_path),
        state.config.default_profile_id()
    );
    let config_writable = state.config.is_config_writable();

    Json(SystemCapabilitiesResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        transcode_enabled: global.media.transcode_enabled,
        ffmpeg_available: ffmpeg.available,
        ffprobe_available: ffprobe.available,
        ffmpeg_version: ffmpeg.version,
        ffprobe_version: ffprobe.version,
        max_image_thumb_bytes: global.media.max_image_thumb_bytes,
        index_max_entries: global.cache.index_max_entries,
        default_profile_id,
        config_path: state.config.config_path().to_string_lossy().into_owned(),
        config_writable,
    })
}
