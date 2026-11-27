use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Wrapper for secret values ensuring they are never exposed via `Debug` or `Display`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the underlying secret strictly for signing S3 requests or writing `config.toml`.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Precedence source for a resolved configuration value or profile override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    Cli,
    Env,
    Dotenv,
    ConfigFile,
    Default,
}

/// Origin of a registered profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProfileSource {
    ConfigFile,
    RuntimeOverride,
}

/// Structured log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Pretty,
    Json,
}

/// S3 SDK checksum calculation and validation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumMode {
    #[default]
    WhenRequired,
    WhenSupported,
}

impl ChecksumMode {
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "when_required" | "whenrequired" => Some(Self::WhenRequired),
            "when_supported" | "whensupported" => Some(Self::WhenSupported),
            _ => None,
        }
    }
}

impl LogFormat {
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pretty" => Some(Self::Pretty),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// `[server]` configuration table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub listen_addr: SocketAddr,
    pub log_level: String,
    pub log_format: LogFormat,
    pub cors_allowed_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::from(([0, 0, 0, 0], 8080)),
            log_level: "info".to_string(),
            log_format: LogFormat::Pretty,
            cors_allowed_origins: vec![
                "http://localhost:5173".to_string(),
                "http://127.0.0.1:5173".to_string(),
            ],
        }
    }
}

/// `[cache]` configuration table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    pub dir: PathBuf,
    pub index_max_entries: usize,
    pub index_ttl_secs: u64,
    pub thumbnail_cache_max_mb: u64,
    pub remux_cache_max_mb: u64,
    pub remux_session_ttl_secs: u64,
    pub stream_chunk_bytes: usize,
    pub stream_prefetch_chunks: usize,
    pub stream_cache_max_mb: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("./.cache/s3nav"),
            index_max_entries: 50_000,
            index_ttl_secs: 60,
            thumbnail_cache_max_mb: 512,
            remux_cache_max_mb: 2048,
            remux_session_ttl_secs: 600,
            stream_chunk_bytes: 2 * 1024 * 1024,
            stream_prefetch_chunks: 3,
            stream_cache_max_mb: 128,
        }
    }
}

/// `[media]` configuration table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    pub max_image_thumb_bytes: u64,
    pub ffmpeg_max_concurrency: usize,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub transcode_enabled: bool,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            max_image_thumb_bytes: 64 * 1024 * 1024,
            ffmpeg_max_concurrency: 2,
            ffmpeg_path: "ffmpeg".to_string(),
            ffprobe_path: "ffprobe".to_string(),
            transcode_enabled: false,
        }
    }
}

/// `[security]` configuration table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub permissions_ttl_secs: u64,
    pub allow_private_endpoints: bool,
    pub allow_metadata_ip: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            permissions_ttl_secs: 300,
            allow_private_endpoints: true,
            allow_metadata_ip: false,
        }
    }
}

/// Resolved global runtime settings across all 5 precedence tiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalConfig {
    pub config_path: PathBuf,
    pub server: ServerConfig,
    pub cache: CacheConfig,
    pub media: MediaConfig,
    pub security: SecurityConfig,
}

/// Serialized representation of `config.toml` persisted on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    pub server: ServerConfig,
    pub cache: CacheConfig,
    pub media: MediaConfig,
    pub security: SecurityConfig,
    #[serde(default)]
    pub profiles: Vec<StoredProfile>,
}

/// Profile structure as stored inside `config.toml` `[[profiles]]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProfile {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    #[serde(default = "default_region")]
    pub region: String,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_access_key: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<SecretString>,
    #[serde(default)]
    pub force_path_style: bool,
    #[serde(default)]
    pub request_checksum_calculation: ChecksumMode,
    #[serde(default)]
    pub response_checksum_validation: ChecksumMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_bundle_path: Option<PathBuf>,
    #[serde(default)]
    pub allow_insecure_tls: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_bucket: Option<String>,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_read_timeout")]
    pub read_timeout_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_presign_ttl")]
    pub presign_ttl_secs: u64,
}

pub fn default_region() -> String {
    "us-east-1".to_string()
}

pub const fn default_connect_timeout() -> u64 {
    5
}

pub const fn default_read_timeout() -> u64 {
    30
}

pub const fn default_max_retries() -> u32 {
    3
}

pub const fn default_presign_ttl() -> u64 {
    900
}

/// Optional S3 connection overrides collected from Tiers 1–3 (CLI > Env > .env).
#[derive(Debug, Clone, Default)]
pub struct S3OverrideLayer {
    pub profile_name: Option<(String, ConfigSource)>,
    pub endpoint_url: Option<(Option<String>, ConfigSource)>,
    pub region: Option<(String, ConfigSource)>,
    pub anonymous: Option<(bool, ConfigSource)>,
    pub access_key_id: Option<(Option<String>, ConfigSource)>,
    pub secret_access_key: Option<(Option<SecretString>, ConfigSource)>,
    pub session_token: Option<(Option<SecretString>, ConfigSource)>,
    pub force_path_style: Option<(bool, ConfigSource)>,
    pub request_checksum_calculation: Option<(ChecksumMode, ConfigSource)>,
    pub response_checksum_validation: Option<(ChecksumMode, ConfigSource)>,
    pub ca_bundle_path: Option<(Option<PathBuf>, ConfigSource)>,
    pub allow_insecure_tls: Option<(bool, ConfigSource)>,
    pub root_prefix: Option<(Option<String>, ConfigSource)>,
    pub default_bucket: Option<(Option<String>, ConfigSource)>,
    pub connect_timeout_secs: Option<(u64, ConfigSource)>,
    pub read_timeout_secs: Option<(u64, ConfigSource)>,
    pub max_retries: Option<(u32, ConfigSource)>,
    pub presign_ttl_secs: Option<(u64, ConfigSource)>,
}

impl S3OverrideLayer {
    pub fn has_any(&self) -> bool {
        self.profile_name.is_some()
            || self.endpoint_url.is_some()
            || self.region.is_some()
            || self.anonymous.is_some()
            || self.access_key_id.is_some()
            || self.secret_access_key.is_some()
            || self.session_token.is_some()
            || self.force_path_style.is_some()
            || self.request_checksum_calculation.is_some()
            || self.response_checksum_validation.is_some()
            || self.ca_bundle_path.is_some()
            || self.allow_insecure_tls.is_some()
            || self.root_prefix.is_some()
            || self.default_bucket.is_some()
            || self.connect_timeout_secs.is_some()
            || self.read_timeout_secs.is_some()
            || self.max_retries.is_some()
            || self.presign_ttl_secs.is_some()
    }
}

/// Effective runtime profile resolved with overrides and revision tracking.
#[derive(Debug, Clone)]
pub struct EffectiveProfile {
    pub stored: StoredProfile,
    pub revision: u64,
    pub source: ProfileSource,
    pub writable: bool,
    pub overridden_fields: HashMap<String, ConfigSource>,
}

impl EffectiveProfile {
    pub fn to_response(&self, is_default: bool) -> ProfileResponse {
        let p = &self.stored;
        ProfileResponse {
            id: p.id.clone(),
            name: p.name.clone(),
            is_default,
            endpoint_url: p.endpoint_url.clone(),
            region: p.region.clone(),
            anonymous: p.anonymous,
            access_key_id: p.access_key_id.clone(),
            access_key_id_masked: p.access_key_id.as_deref().map(mask_access_key_id),
            has_secret_access_key: p.secret_access_key.as_ref().is_some_and(|s| !s.is_empty()),
            has_session_token: p.session_token.as_ref().is_some_and(|s| !s.is_empty()),
            force_path_style: p.force_path_style,
            request_checksum_calculation: p.request_checksum_calculation,
            response_checksum_validation: p.response_checksum_validation,
            ca_bundle_path: p
                .ca_bundle_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            allow_insecure_tls: p.allow_insecure_tls,
            root_prefix: p.root_prefix.clone(),
            default_bucket: p.default_bucket.clone(),
            connect_timeout_secs: p.connect_timeout_secs,
            read_timeout_secs: p.read_timeout_secs,
            max_retries: p.max_retries,
            presign_ttl_secs: p.presign_ttl_secs,
            source: self.source,
            writable: self.writable,
            overridden_fields: self.overridden_fields.clone(),
        }
    }
}

/// Public redacted profile representation returned by HTTP endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProfileResponse {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub endpoint_url: Option<String>,
    pub region: String,
    pub anonymous: bool,
    pub access_key_id: Option<String>,
    pub access_key_id_masked: Option<String>,
    pub has_secret_access_key: bool,
    pub has_session_token: bool,
    pub force_path_style: bool,
    pub request_checksum_calculation: ChecksumMode,
    pub response_checksum_validation: ChecksumMode,
    pub ca_bundle_path: Option<String>,
    pub allow_insecure_tls: bool,
    pub root_prefix: Option<String>,
    pub default_bucket: Option<String>,
    pub connect_timeout_secs: u64,
    pub read_timeout_secs: u64,
    pub max_retries: u32,
    pub presign_ttl_secs: u64,
    pub source: ProfileSource,
    pub writable: bool,
    pub overridden_fields: HashMap<String, ConfigSource>,
}

/// List of profiles and active default profile identifier.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProfileListResponse {
    pub default_profile_id: Option<String>,
    pub profiles: Vec<ProfileResponse>,
}

/// Payload for creating a new persisted connection profile (`POST /api/v1/profiles`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateProfileRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub endpoint_url: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default)]
    pub access_key_id: Option<String>,
    #[serde(default)]
    pub secret_access_key: Option<String>,
    #[serde(default)]
    pub session_token: Option<String>,
    #[serde(default)]
    pub force_path_style: bool,
    #[serde(default)]
    pub request_checksum_calculation: ChecksumMode,
    #[serde(default)]
    pub response_checksum_validation: ChecksumMode,
    #[serde(default)]
    pub ca_bundle_path: Option<String>,
    #[serde(default)]
    pub allow_insecure_tls: bool,
    #[serde(default)]
    pub root_prefix: Option<String>,
    #[serde(default)]
    pub default_bucket: Option<String>,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_read_timeout")]
    pub read_timeout_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_presign_ttl")]
    pub presign_ttl_secs: u64,
    #[serde(default)]
    pub set_as_default: bool,
}

/// Payload for updating an existing profile (`PUT /api/v1/profiles/{profile_id}`).
///
/// Omitting `secret_access_key` (`None`) preserves the stored secret; passing `Some("")` clears it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateProfileRequest {
    pub name: String,
    #[serde(default)]
    pub endpoint_url: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default)]
    pub access_key_id: Option<String>,
    #[serde(default)]
    pub secret_access_key: Option<String>,
    #[serde(default)]
    pub session_token: Option<String>,
    #[serde(default)]
    pub force_path_style: bool,
    #[serde(default)]
    pub request_checksum_calculation: ChecksumMode,
    #[serde(default)]
    pub response_checksum_validation: ChecksumMode,
    #[serde(default)]
    pub ca_bundle_path: Option<String>,
    #[serde(default)]
    pub allow_insecure_tls: bool,
    #[serde(default)]
    pub root_prefix: Option<String>,
    #[serde(default)]
    pub default_bucket: Option<String>,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_read_timeout")]
    pub read_timeout_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_presign_ttl")]
    pub presign_ttl_secs: u64,
    #[serde(default)]
    pub set_as_default: Option<bool>,
}

/// Request payload for testing unsaved connection settings before saving.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdhocTestProfileRequest {
    #[serde(default)]
    pub reuse_secret_from_profile_id: Option<String>,
    #[serde(default)]
    pub endpoint_url: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default)]
    pub access_key_id: Option<String>,
    #[serde(default)]
    pub secret_access_key: Option<String>,
    #[serde(default)]
    pub session_token: Option<String>,
    #[serde(default)]
    pub force_path_style: bool,
    #[serde(default)]
    pub request_checksum_calculation: ChecksumMode,
    #[serde(default)]
    pub response_checksum_validation: ChecksumMode,
    #[serde(default)]
    pub ca_bundle_path: Option<String>,
    #[serde(default)]
    pub allow_insecure_tls: bool,
    #[serde(default)]
    pub root_prefix: Option<String>,
    #[serde(default)]
    pub default_bucket: Option<String>,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_read_timeout")]
    pub read_timeout_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_presign_ttl")]
    pub presign_ttl_secs: u64,
}

/// Diagnostic result returned by profile connectivity tests.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProfileTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub probe_operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_endpoint: Option<String>,
    pub path_style: bool,
    pub checksum_mode: ChecksumMode,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// Masks an access key ID safely for display (`AKIA••••MPLE`).
pub fn mask_access_key_id(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "••••".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}••••{suffix}")
}

/// Normalizes a profile name or slug into a URL-safe identifier (`[a-z0-9-]`).
pub fn slugify_profile_id(raw: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}
