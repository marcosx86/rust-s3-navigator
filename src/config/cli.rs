use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

/// CLI flags for `s3-navigator`.
///
/// Environment fallbacks are intentionally NOT attached via clap attributes so
/// the loader can distinguish Tier 1 (CLI) from Tier 2 (Process Env) and Tier 3 (`.env`).
#[derive(Parser, Debug, Default, Clone)]
#[command(
    name = "s3-navigator",
    version,
    about = "Rust S3-compatible object navigator and media explorer"
)]
pub struct CliArgs {
    // --- Utility Modes ---
    /// Export OpenAPI 3.1 JSON schema to the given path and exit cleanly.
    #[arg(long, value_name = "PATH")]
    pub export_openapi: Option<PathBuf>,

    /// Load and validate all 5 configuration tiers, print redacted summary, and exit.
    #[arg(long)]
    pub validate_config: bool,

    /// Probe local `/healthz` on the configured listen port and exit 0 if healthy.
    #[arg(long)]
    pub healthcheck: bool,

    // --- Config & Server ---
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    #[arg(long, value_name = "PATH")]
    pub dotenv_path: Option<PathBuf>,

    #[arg(long, value_name = "ADDR")]
    pub listen_addr: Option<SocketAddr>,

    #[arg(long, value_name = "FILTER")]
    pub log_level: Option<String>,

    #[arg(long, value_name = "pretty|json")]
    pub log_format: Option<String>,

    #[arg(long, value_delimiter = ',', value_name = "ORIGINS")]
    pub cors_allowed_origins: Option<Vec<String>>,

    // --- Cache & Streaming ---
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[arg(long)]
    pub index_max_entries: Option<usize>,

    #[arg(long)]
    pub index_ttl_secs: Option<u64>,

    #[arg(long)]
    pub thumbnail_cache_max_mb: Option<u64>,

    #[arg(long)]
    pub remux_cache_max_mb: Option<u64>,

    #[arg(long)]
    pub remux_session_ttl_secs: Option<u64>,

    #[arg(long)]
    pub stream_chunk_bytes: Option<usize>,

    #[arg(long)]
    pub stream_prefetch_chunks: Option<usize>,

    #[arg(long)]
    pub stream_cache_max_mb: Option<u64>,

    // --- Media ---
    #[arg(long)]
    pub max_image_thumb_bytes: Option<u64>,

    #[arg(long)]
    pub ffmpeg_max_concurrency: Option<usize>,

    #[arg(long)]
    pub ffmpeg_path: Option<String>,

    #[arg(long)]
    pub ffprobe_path: Option<String>,

    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub transcode_enabled: Option<bool>,

    // --- Security ---
    #[arg(long)]
    pub permissions_ttl_secs: Option<u64>,

    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub allow_private_endpoints: Option<bool>,

    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub allow_metadata_ip: Option<bool>,

    // --- S3 Profile Overrides (Tier 1) ---
    #[arg(long)]
    pub profile_name: Option<String>,

    #[arg(long)]
    pub endpoint_url: Option<String>,

    #[arg(long)]
    pub region: Option<String>,

    #[arg(long)]
    pub access_key_id: Option<String>,

    #[arg(long)]
    pub secret_access_key: Option<String>,

    #[arg(long)]
    pub session_token: Option<String>,

    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub anonymous: Option<bool>,

    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub force_path_style: Option<bool>,

    #[arg(long, value_name = "when_required|when_supported")]
    pub request_checksum_calculation: Option<String>,

    #[arg(long, value_name = "when_required|when_supported")]
    pub response_checksum_validation: Option<String>,

    #[arg(long, value_name = "PATH")]
    pub ca_bundle_path: Option<PathBuf>,

    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub allow_insecure_tls: Option<bool>,

    #[arg(long)]
    pub root_prefix: Option<String>,

    #[arg(long)]
    pub default_bucket: Option<String>,

    #[arg(long)]
    pub connect_timeout_secs: Option<u64>,

    #[arg(long)]
    pub read_timeout_secs: Option<u64>,

    #[arg(long)]
    pub max_retries: Option<u32>,

    #[arg(long)]
    pub presign_ttl_secs: Option<u64>,
}
