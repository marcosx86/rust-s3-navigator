use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use tokio::net::lookup_host;
use tracing_subscriber::EnvFilter;
use url::{Host, Url};

use crate::config::cli::CliArgs;
use crate::config::model::{
    CacheConfig, ChecksumMode, ConfigSource, EffectiveProfile, FileConfig, GlobalConfig, LogFormat,
    MediaConfig, ProfileSource, S3OverrideLayer, SecretString, SecurityConfig, ServerConfig,
    StoredProfile, default_connect_timeout, default_max_retries, default_presign_ttl,
    default_read_timeout, default_region, slugify_profile_id,
};
use crate::error::AppError;

/// Complete output of the 5-tier configuration loader.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub global: GlobalConfig,
    pub file_config: FileConfig,
    pub default_profile_id: Option<String>,
    pub profiles: Vec<EffectiveProfile>,
    pub overrides: S3OverrideLayer,
}

/// Loads configuration strictly across the 5 precedence tiers using OS env (`std::env::vars()`).
pub fn load_config(cli: &CliArgs) -> Result<LoadedConfig, AppError> {
    let process_env: HashMap<String, String> = std::env::vars().collect();
    load_config_with_env(cli, &process_env)
}

/// Loads configuration strictly across the 5 precedence tiers using an injected process env map.
///
/// Tier 1: CLI arguments
/// Tier 2: Process environment (`S3NAV_*`, then `AWS_*` fallback for S3 profile settings)
/// Tier 3: `.env` file (non-overwriting against Tier 2)
/// Tier 4: `config.toml` file
/// Tier 5: Built-in defaults or fail-fast validation error
pub fn load_config_with_env(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
) -> Result<LoadedConfig, AppError> {
    let dotenv_map = load_dotenv_map(cli, process_env)?;
    let config_path = resolve_config_path(cli, process_env, &dotenv_map)?;

    let mut file_config = load_file_config(&config_path)?;

    let server = resolve_server_config(cli, process_env, &dotenv_map, &file_config.server)?;
    let cache = resolve_cache_config(cli, process_env, &dotenv_map, &file_config.cache)?;
    let media = resolve_media_config(cli, process_env, &dotenv_map, &file_config.media)?;
    let security = resolve_security_config(cli, process_env, &dotenv_map, &file_config.security)?;

    let global = GlobalConfig {
        config_path,
        server,
        cache,
        media,
        security,
    };

    validate_global_config(&global)?;

    // Keep FileConfig synchronized with resolved global defaults for clean display/save behavior.
    file_config.server = global.server.clone();
    file_config.cache = global.cache.clone();
    file_config.media = global.media.clone();
    file_config.security = global.security.clone();

    let overrides = resolve_s3_overrides(cli, process_env, &dotenv_map)?;
    let (profiles, default_profile_id) =
        materialize_profiles(&file_config, &overrides, &global.security)?;

    Ok(LoadedConfig {
        global,
        file_config,
        default_profile_id,
        profiles,
        overrides,
    })
}

fn load_dotenv_map(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
) -> Result<HashMap<String, String>, AppError> {
    let explicit_path = cli
        .dotenv_path
        .clone()
        .or_else(|| non_empty_map_val(process_env, "S3NAV_DOTENV_PATH").map(PathBuf::from));

    let path = match explicit_path {
        Some(p) => {
            if !p.exists() {
                return Err(AppError::config_invalid(format!(
                    "Explicit dotenv path '{}' does not exist.",
                    p.display()
                )));
            }
            p
        }
        None => {
            let default = PathBuf::from(".env");
            if !default.exists() {
                return Ok(HashMap::new());
            }
            default
        }
    };

    let iter = dotenvy::from_path_iter(&path).map_err(|err| {
        AppError::config_invalid(format!(
            "Failed to open dotenv file '{}': {err}",
            path.display()
        ))
    })?;

    let mut map = HashMap::new();
    for item in iter {
        let (k, v) = item.map_err(|err| {
            AppError::config_invalid(format!(
                "Malformed entry in dotenv file '{}': {err}",
                path.display()
            ))
        })?;
        map.insert(k, v);
    }
    Ok(map)
}

fn resolve_config_path(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
) -> Result<PathBuf, AppError> {
    let path = if let Some(ref cli_path) = cli.config {
        cli_path.clone()
    } else if let Some(env_path) = non_empty_map_val(process_env, "S3NAV_CONFIG_PATH") {
        PathBuf::from(env_path)
    } else if let Some(dotenv_path) = non_empty_map_val(dotenv_map, "S3NAV_CONFIG_PATH") {
        PathBuf::from(dotenv_path)
    } else {
        PathBuf::from("./config.toml")
    };

    if path.is_dir() {
        return Err(AppError::config_invalid(format!(
            "Config path '{}' points to a directory rather than a TOML file.",
            path.display()
        )));
    }
    Ok(path)
}

fn load_file_config(path: &Path) -> Result<FileConfig, AppError> {
    if !path.exists() {
        return Ok(FileConfig::default());
    }
    let contents = std::fs::read_to_string(path).map_err(|err| {
        AppError::config_invalid(format!(
            "Failed to read config file '{}': {err}",
            path.display()
        ))
    })?;
    let parsed: FileConfig = toml::from_str(&contents).map_err(|err| {
        AppError::config_invalid(format!(
            "Malformed TOML in config file '{}': {err}",
            path.display()
        ))
    })?;
    Ok(parsed)
}

fn resolve_server_config(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
    file: &ServerConfig,
) -> Result<ServerConfig, AppError> {
    let listen_addr = resolve_parsed::<SocketAddr>(
        cli.listen_addr,
        process_env,
        dotenv_map,
        "S3NAV_LISTEN_ADDR",
        file.listen_addr,
        |s| s.parse::<SocketAddr>().map_err(|e| e.to_string()),
    )?;

    let log_level = resolve_string(
        cli.log_level.clone(),
        process_env,
        dotenv_map,
        "S3NAV_LOG_LEVEL",
        file.log_level.clone(),
    );

    let log_format = resolve_parsed::<LogFormat>(
        cli.log_format
            .as_deref()
            .map(|s| {
                LogFormat::parse_str(s).ok_or_else(|| {
                    AppError::config_invalid(format!(
                        "Invalid --log-format '{s}': expected 'pretty' or 'json'."
                    ))
                })
            })
            .transpose()?,
        process_env,
        dotenv_map,
        "S3NAV_LOG_FORMAT",
        file.log_format,
        |s| {
            LogFormat::parse_str(s).ok_or_else(|| format!("expected 'pretty' or 'json', got '{s}'"))
        },
    )?;

    let cors_allowed_origins = if let Some(ref origins) = cli.cors_allowed_origins {
        origins
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else if let Some(raw) = non_empty_map_val(process_env, "S3NAV_CORS_ALLOWED_ORIGINS")
        .or_else(|| non_empty_map_val(dotenv_map, "S3NAV_CORS_ALLOWED_ORIGINS"))
    {
        raw.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        file.cors_allowed_origins.clone()
    };

    Ok(ServerConfig {
        listen_addr,
        log_level,
        log_format,
        cors_allowed_origins,
    })
}

fn resolve_cache_config(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
    file: &CacheConfig,
) -> Result<CacheConfig, AppError> {
    let dir = resolve_parsed::<PathBuf>(
        cli.cache_dir.clone(),
        process_env,
        dotenv_map,
        "S3NAV_CACHE_DIR",
        file.dir.clone(),
        |s| Ok(PathBuf::from(s.trim())),
    )?;

    Ok(CacheConfig {
        dir,
        index_max_entries: resolve_parsed(
            cli.index_max_entries,
            process_env,
            dotenv_map,
            "S3NAV_INDEX_MAX_ENTRIES",
            file.index_max_entries,
            parse_from_str,
        )?,
        index_ttl_secs: resolve_parsed(
            cli.index_ttl_secs,
            process_env,
            dotenv_map,
            "S3NAV_INDEX_TTL_SECS",
            file.index_ttl_secs,
            parse_from_str,
        )?,
        thumbnail_cache_max_mb: resolve_parsed(
            cli.thumbnail_cache_max_mb,
            process_env,
            dotenv_map,
            "S3NAV_THUMBNAIL_CACHE_MAX_MB",
            file.thumbnail_cache_max_mb,
            parse_from_str,
        )?,
        remux_cache_max_mb: resolve_parsed(
            cli.remux_cache_max_mb,
            process_env,
            dotenv_map,
            "S3NAV_REMUX_CACHE_MAX_MB",
            file.remux_cache_max_mb,
            parse_from_str,
        )?,
        remux_session_ttl_secs: resolve_parsed(
            cli.remux_session_ttl_secs,
            process_env,
            dotenv_map,
            "S3NAV_REMUX_SESSION_TTL_SECS",
            file.remux_session_ttl_secs,
            parse_from_str,
        )?,
        stream_chunk_bytes: resolve_parsed(
            cli.stream_chunk_bytes,
            process_env,
            dotenv_map,
            "S3NAV_STREAM_CHUNK_BYTES",
            file.stream_chunk_bytes,
            parse_from_str,
        )?,
        stream_prefetch_chunks: resolve_parsed(
            cli.stream_prefetch_chunks,
            process_env,
            dotenv_map,
            "S3NAV_STREAM_PREFETCH_CHUNKS",
            file.stream_prefetch_chunks,
            parse_from_str,
        )?,
        stream_cache_max_mb: resolve_parsed(
            cli.stream_cache_max_mb,
            process_env,
            dotenv_map,
            "S3NAV_STREAM_CACHE_MAX_MB",
            file.stream_cache_max_mb,
            parse_from_str,
        )?,
    })
}

fn resolve_media_config(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
    file: &MediaConfig,
) -> Result<MediaConfig, AppError> {
    Ok(MediaConfig {
        max_image_thumb_bytes: resolve_parsed(
            cli.max_image_thumb_bytes,
            process_env,
            dotenv_map,
            "S3NAV_MAX_IMAGE_THUMB_BYTES",
            file.max_image_thumb_bytes,
            parse_from_str,
        )?,
        ffmpeg_max_concurrency: resolve_parsed(
            cli.ffmpeg_max_concurrency,
            process_env,
            dotenv_map,
            "S3NAV_FFMPEG_MAX_CONCURRENCY",
            file.ffmpeg_max_concurrency,
            parse_from_str,
        )?,
        ffmpeg_path: resolve_string(
            cli.ffmpeg_path.clone(),
            process_env,
            dotenv_map,
            "S3NAV_FFMPEG_PATH",
            file.ffmpeg_path.clone(),
        ),
        ffprobe_path: resolve_string(
            cli.ffprobe_path.clone(),
            process_env,
            dotenv_map,
            "S3NAV_FFPROBE_PATH",
            file.ffprobe_path.clone(),
        ),
        transcode_enabled: resolve_parsed(
            cli.transcode_enabled,
            process_env,
            dotenv_map,
            "S3NAV_TRANSCODE_ENABLED",
            file.transcode_enabled,
            parse_bool_str,
        )?,
    })
}

fn resolve_security_config(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
    file: &SecurityConfig,
) -> Result<SecurityConfig, AppError> {
    Ok(SecurityConfig {
        permissions_ttl_secs: resolve_parsed(
            cli.permissions_ttl_secs,
            process_env,
            dotenv_map,
            "S3NAV_PERMISSIONS_TTL_SECS",
            file.permissions_ttl_secs,
            parse_from_str,
        )?,
        allow_private_endpoints: resolve_parsed(
            cli.allow_private_endpoints,
            process_env,
            dotenv_map,
            "S3NAV_ALLOW_PRIVATE_ENDPOINTS",
            file.allow_private_endpoints,
            parse_bool_str,
        )?,
        allow_metadata_ip: resolve_parsed(
            cli.allow_metadata_ip,
            process_env,
            dotenv_map,
            "S3NAV_ALLOW_METADATA_IP",
            file.allow_metadata_ip,
            parse_bool_str,
        )?,
    })
}

fn resolve_s3_overrides(
    cli: &CliArgs,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
) -> Result<S3OverrideLayer, AppError> {
    let profile_name = resolve_s3_value::<String>(
        cli.profile_name.clone(),
        "S3NAV_PROFILE_NAME",
        &[],
        process_env,
        dotenv_map,
        |s| Ok(s.trim().to_string()),
    )?;

    let endpoint_url = resolve_s3_value::<Option<String>>(
        cli.endpoint_url
            .as_ref()
            .map(|s| (!s.trim().is_empty()).then(|| s.trim().to_string())),
        "S3NAV_ENDPOINT_URL",
        &["AWS_ENDPOINT_URL"],
        process_env,
        dotenv_map,
        |s| Ok(Some(s.trim().to_string())),
    )?;

    let region = resolve_s3_value::<String>(
        cli.region.clone(),
        "S3NAV_REGION",
        &["AWS_REGION", "AWS_DEFAULT_REGION"],
        process_env,
        dotenv_map,
        |s| Ok(s.trim().to_string()),
    )?;

    let anonymous = resolve_s3_value::<bool>(
        cli.anonymous,
        "S3NAV_ANONYMOUS",
        &[],
        process_env,
        dotenv_map,
        parse_bool_str,
    )?;

    let access_key_id = resolve_s3_value::<Option<String>>(
        cli.access_key_id
            .as_ref()
            .map(|s| (!s.trim().is_empty()).then(|| s.trim().to_string())),
        "S3NAV_ACCESS_KEY_ID",
        &["AWS_ACCESS_KEY_ID"],
        process_env,
        dotenv_map,
        |s| Ok(Some(s.trim().to_string())),
    )?;

    let secret_access_key = resolve_s3_value::<Option<SecretString>>(
        cli.secret_access_key
            .as_ref()
            .map(|s| (!s.is_empty()).then(|| SecretString::new(s.clone()))),
        "S3NAV_SECRET_ACCESS_KEY",
        &["AWS_SECRET_ACCESS_KEY"],
        process_env,
        dotenv_map,
        |s| Ok(Some(SecretString::new(s.to_string()))),
    )?;

    let session_token = resolve_s3_value::<Option<SecretString>>(
        cli.session_token
            .as_ref()
            .map(|s| (!s.is_empty()).then(|| SecretString::new(s.clone()))),
        "S3NAV_SESSION_TOKEN",
        &["AWS_SESSION_TOKEN"],
        process_env,
        dotenv_map,
        |s| Ok(Some(SecretString::new(s.to_string()))),
    )?;

    let force_path_style = resolve_s3_value::<bool>(
        cli.force_path_style,
        "S3NAV_FORCE_PATH_STYLE",
        &[],
        process_env,
        dotenv_map,
        parse_bool_str,
    )?;

    let request_checksum_calculation = resolve_s3_value::<ChecksumMode>(
        cli.request_checksum_calculation
            .as_deref()
            .map(|s| {
                ChecksumMode::parse_str(s).ok_or_else(|| {
                    AppError::config_invalid(format!(
                        "Invalid --request-checksum-calculation '{s}': expected 'when_required' or 'when_supported'."
                    ))
                })
            })
            .transpose()?,
        "S3NAV_REQUEST_CHECKSUM_CALCULATION",
        &[],
        process_env,
        dotenv_map,
        |s| {
            ChecksumMode::parse_str(s).ok_or_else(|| {
                format!("expected 'when_required' or 'when_supported', got '{s}'")
            })
        },
    )?;

    let response_checksum_validation = resolve_s3_value::<ChecksumMode>(
        cli.response_checksum_validation
            .as_deref()
            .map(|s| {
                ChecksumMode::parse_str(s).ok_or_else(|| {
                    AppError::config_invalid(format!(
                        "Invalid --response-checksum-validation '{s}': expected 'when_required' or 'when_supported'."
                    ))
                })
            })
            .transpose()?,
        "S3NAV_RESPONSE_CHECKSUM_VALIDATION",
        &[],
        process_env,
        dotenv_map,
        |s| {
            ChecksumMode::parse_str(s).ok_or_else(|| {
                format!("expected 'when_required' or 'when_supported', got '{s}'")
            })
        },
    )?;

    let ca_bundle_path = resolve_s3_value::<Option<PathBuf>>(
        cli.ca_bundle_path.as_ref().map(|p| Some(p.clone())),
        "S3NAV_CA_BUNDLE_PATH",
        &["AWS_CA_BUNDLE"],
        process_env,
        dotenv_map,
        |s| Ok(Some(PathBuf::from(s.trim()))),
    )?;

    let allow_insecure_tls = resolve_s3_value::<bool>(
        cli.allow_insecure_tls,
        "S3NAV_ALLOW_INSECURE_TLS",
        &[],
        process_env,
        dotenv_map,
        parse_bool_str,
    )?;

    let root_prefix = resolve_s3_value::<Option<String>>(
        cli.root_prefix
            .as_ref()
            .map(|s| (!s.trim().is_empty()).then(|| s.trim().to_string())),
        "S3NAV_ROOT_PREFIX",
        &[],
        process_env,
        dotenv_map,
        |s| Ok(Some(s.trim().to_string())),
    )?;

    let default_bucket = resolve_s3_value::<Option<String>>(
        cli.default_bucket
            .as_ref()
            .map(|s| (!s.trim().is_empty()).then(|| s.trim().to_string())),
        "S3NAV_DEFAULT_BUCKET",
        &[],
        process_env,
        dotenv_map,
        |s| Ok(Some(s.trim().to_string())),
    )?;

    let connect_timeout_secs = resolve_s3_value::<u64>(
        cli.connect_timeout_secs,
        "S3NAV_CONNECT_TIMEOUT_SECS",
        &[],
        process_env,
        dotenv_map,
        parse_from_str,
    )?;

    let read_timeout_secs = resolve_s3_value::<u64>(
        cli.read_timeout_secs,
        "S3NAV_READ_TIMEOUT_SECS",
        &[],
        process_env,
        dotenv_map,
        parse_from_str,
    )?;

    let max_retries = resolve_s3_value::<u32>(
        cli.max_retries,
        "S3NAV_MAX_RETRIES",
        &[],
        process_env,
        dotenv_map,
        parse_from_str,
    )?;

    let presign_ttl_secs = resolve_s3_value::<u64>(
        cli.presign_ttl_secs,
        "S3NAV_PRESIGN_TTL_SECS",
        &[],
        process_env,
        dotenv_map,
        parse_from_str,
    )?;

    Ok(S3OverrideLayer {
        profile_name,
        endpoint_url,
        region,
        anonymous,
        access_key_id,
        secret_access_key,
        session_token,
        force_path_style,
        request_checksum_calculation,
        response_checksum_validation,
        ca_bundle_path,
        allow_insecure_tls,
        root_prefix,
        default_bucket,
        connect_timeout_secs,
        read_timeout_secs,
        max_retries,
        presign_ttl_secs,
    })
}

pub(crate) fn materialize_profiles(
    file_config: &FileConfig,
    overrides: &S3OverrideLayer,
    security: &SecurityConfig,
) -> Result<(Vec<EffectiveProfile>, Option<String>), AppError> {
    let mut seen_ids = HashSet::new();
    for p in &file_config.profiles {
        if !seen_ids.insert(p.id.clone()) {
            return Err(AppError::config_invalid(format!(
                "Duplicate profile id '{}' in config.toml.",
                p.id
            )));
        }
    }

    let mut default_id = file_config.default_profile.clone();
    if let Some(ref def) = default_id
        && !file_config.profiles.iter().any(|p| &p.id == def)
    {
        return Err(AppError::config_invalid(format!(
            "default_profile '{def}' does not match any profile in config.toml."
        )));
    }
    if default_id.is_none() && !file_config.profiles.is_empty() {
        default_id = Some(file_config.profiles[0].id.clone());
    }

    // Determine which stored profile receives Tier 1–3 runtime overrides, if any.
    let target_override_id: Option<String> = if overrides.has_any() {
        if let Some((ref name, _)) = overrides.profile_name {
            let slug = slugify_profile_id(name);
            file_config
                .profiles
                .iter()
                .find(|p| p.id == *name || p.id == slug || p.name == *name)
                .map(|p| p.id.clone())
                .or_else(|| default_id.clone())
        } else {
            default_id.clone()
        }
    } else {
        None
    };

    let mut effective_profiles = Vec::with_capacity(file_config.profiles.len() + 1);

    for stored in &file_config.profiles {
        let mut candidate = stored.clone();
        let mut overridden_fields = HashMap::new();
        if target_override_id.as_deref() == Some(stored.id.as_str()) {
            apply_override_layer(&mut candidate, overrides, &mut overridden_fields);
        }
        validate_stored_profile(&candidate, security)?;
        effective_profiles.push(EffectiveProfile {
            stored: candidate,
            revision: 1,
            source: ProfileSource::ConfigFile,
            writable: true,
            overridden_fields,
        });
    }

    // If no stored profile matched and CLI/Env/.env supplied S3 connection parameters, synthesize runtime profile.
    if target_override_id.is_none() && overrides.has_any() {
        let name = overrides
            .profile_name
            .as_ref()
            .map(|(v, _)| v.clone())
            .unwrap_or_else(|| "Runtime Override".to_string());
        let id = overrides
            .profile_name
            .as_ref()
            .map(|(v, _)| slugify_profile_id(v))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "env-default".to_string());

        let mut synthetic = StoredProfile {
            id: id.clone(),
            name,
            endpoint_url: None,
            region: default_region(),
            anonymous: false,
            access_key_id: None,
            secret_access_key: None,
            session_token: None,
            force_path_style: false,
            request_checksum_calculation: ChecksumMode::WhenRequired,
            response_checksum_validation: ChecksumMode::WhenRequired,
            ca_bundle_path: None,
            allow_insecure_tls: false,
            root_prefix: None,
            default_bucket: None,
            connect_timeout_secs: default_connect_timeout(),
            read_timeout_secs: default_read_timeout(),
            max_retries: default_max_retries(),
            presign_ttl_secs: default_presign_ttl(),
        };
        let mut overridden_fields = HashMap::new();
        apply_override_layer(&mut synthetic, overrides, &mut overridden_fields);
        validate_stored_profile(&synthetic, security)?;
        default_id = Some(id);
        effective_profiles.push(EffectiveProfile {
            stored: synthetic,
            revision: 1,
            source: ProfileSource::RuntimeOverride,
            writable: false,
            overridden_fields,
        });
    }

    Ok((effective_profiles, default_id))
}

/// Applies Tier 1–3 overrides onto a profile while recording per-field provenance.
pub fn apply_override_layer(
    profile: &mut StoredProfile,
    overrides: &S3OverrideLayer,
    overridden_fields: &mut HashMap<String, ConfigSource>,
) {
    if let Some((ref v, src)) = overrides.endpoint_url {
        profile.endpoint_url = v.clone();
        overridden_fields.insert("endpoint_url".to_string(), src);
    }
    if let Some((ref v, src)) = overrides.region {
        profile.region = v.clone();
        overridden_fields.insert("region".to_string(), src);
    }
    if let Some((v, src)) = overrides.anonymous {
        profile.anonymous = v;
        overridden_fields.insert("anonymous".to_string(), src);
        if v && overrides.access_key_id.is_none()
            && overrides.secret_access_key.is_none()
            && overrides.session_token.is_none()
        {
            profile.access_key_id = None;
            profile.secret_access_key = None;
            profile.session_token = None;
        }
    }
    if let Some((ref v, src)) = overrides.access_key_id {
        profile.access_key_id = v.clone();
        overridden_fields.insert("access_key_id".to_string(), src);
    }
    if let Some((ref v, src)) = overrides.secret_access_key {
        profile.secret_access_key = v.clone();
        overridden_fields.insert("secret_access_key".to_string(), src);
    }
    if let Some((ref v, src)) = overrides.session_token {
        profile.session_token = v.clone();
        overridden_fields.insert("session_token".to_string(), src);
    }
    if let Some((v, src)) = overrides.force_path_style {
        profile.force_path_style = v;
        overridden_fields.insert("force_path_style".to_string(), src);
    }
    if let Some((v, src)) = overrides.request_checksum_calculation {
        profile.request_checksum_calculation = v;
        overridden_fields.insert("request_checksum_calculation".to_string(), src);
    }
    if let Some((v, src)) = overrides.response_checksum_validation {
        profile.response_checksum_validation = v;
        overridden_fields.insert("response_checksum_validation".to_string(), src);
    }
    if let Some((ref v, src)) = overrides.ca_bundle_path {
        profile.ca_bundle_path = v.clone();
        overridden_fields.insert("ca_bundle_path".to_string(), src);
    }
    if let Some((v, src)) = overrides.allow_insecure_tls {
        profile.allow_insecure_tls = v;
        overridden_fields.insert("allow_insecure_tls".to_string(), src);
    }
    if let Some((ref v, src)) = overrides.root_prefix {
        profile.root_prefix = v.clone();
        overridden_fields.insert("root_prefix".to_string(), src);
    }
    if let Some((ref v, src)) = overrides.default_bucket {
        profile.default_bucket = v.clone();
        overridden_fields.insert("default_bucket".to_string(), src);
    }
    if let Some((v, src)) = overrides.connect_timeout_secs {
        profile.connect_timeout_secs = v;
        overridden_fields.insert("connect_timeout_secs".to_string(), src);
    }
    if let Some((v, src)) = overrides.read_timeout_secs {
        profile.read_timeout_secs = v;
        overridden_fields.insert("read_timeout_secs".to_string(), src);
    }
    if let Some((v, src)) = overrides.max_retries {
        profile.max_retries = v;
        overridden_fields.insert("max_retries".to_string(), src);
    }
    if let Some((v, src)) = overrides.presign_ttl_secs {
        profile.presign_ttl_secs = v;
        overridden_fields.insert("presign_ttl_secs".to_string(), src);
    }
}

/// Validates global configuration bounds and syntax.
pub fn validate_global_config(global: &GlobalConfig) -> Result<(), AppError> {
    EnvFilter::try_new(&global.server.log_level).map_err(|err| {
        AppError::config_invalid(format!(
            "Invalid log_level '{}': {err}",
            global.server.log_level
        ))
    })?;

    for origin in &global.server.cors_allowed_origins {
        if origin != "*" {
            let parsed = Url::parse(origin).map_err(|err| {
                AppError::config_invalid(format!("Invalid CORS origin '{origin}': {err}"))
            })?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return Err(AppError::config_invalid(format!(
                    "Invalid CORS origin '{origin}': scheme must be http or https."
                )));
            }
        }
    }

    if global.cache.index_max_entries < 100 {
        return Err(AppError::config_invalid(
            "cache.index_max_entries must be >= 100.",
        ));
    }
    if global.cache.index_ttl_secs < 1 {
        return Err(AppError::config_invalid(
            "cache.index_ttl_secs must be >= 1.",
        ));
    }
    if global.cache.thumbnail_cache_max_mb < 16 {
        return Err(AppError::config_invalid(
            "cache.thumbnail_cache_max_mb must be >= 16.",
        ));
    }
    if global.cache.remux_cache_max_mb < 64 {
        return Err(AppError::config_invalid(
            "cache.remux_cache_max_mb must be >= 64.",
        ));
    }
    if global.cache.remux_session_ttl_secs < 30 {
        return Err(AppError::config_invalid(
            "cache.remux_session_ttl_secs must be >= 30.",
        ));
    }
    if !(65_536..=16_777_216).contains(&global.cache.stream_chunk_bytes) {
        return Err(AppError::config_invalid(
            "cache.stream_chunk_bytes must be between 65536 and 16777216.",
        ));
    }
    if global.cache.stream_prefetch_chunks > 16 {
        return Err(AppError::config_invalid(
            "cache.stream_prefetch_chunks must be <= 16.",
        ));
    }
    if global.cache.stream_cache_max_mb < 16 {
        return Err(AppError::config_invalid(
            "cache.stream_cache_max_mb must be >= 16.",
        ));
    }
    if global.media.max_image_thumb_bytes < 1_048_576 {
        return Err(AppError::config_invalid(
            "media.max_image_thumb_bytes must be >= 1048576.",
        ));
    }
    if !(1..=16).contains(&global.media.ffmpeg_max_concurrency) {
        return Err(AppError::config_invalid(
            "media.ffmpeg_max_concurrency must be between 1 and 16.",
        ));
    }
    if global.security.permissions_ttl_secs < 5 {
        return Err(AppError::config_invalid(
            "security.permissions_ttl_secs must be >= 5.",
        ));
    }
    Ok(())
}

/// Validates a connection profile synchronously (used both at startup and on UI saves).
pub fn validate_stored_profile(
    profile: &StoredProfile,
    security: &SecurityConfig,
) -> Result<(), AppError> {
    if profile.id.trim().is_empty()
        || !profile
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(AppError::validation(format!(
            "Profile id '{}' must match [a-z0-9_-]+.",
            profile.id
        )));
    }
    if profile.name.trim().is_empty() {
        return Err(AppError::validation("Profile name cannot be empty."));
    }
    if profile.region.trim().is_empty() {
        return Err(AppError::validation("Profile region cannot be empty."));
    }

    let has_ak = profile
        .access_key_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_sk = profile
        .secret_access_key
        .as_ref()
        .is_some_and(|s| !s.is_empty());
    let has_st = profile
        .session_token
        .as_ref()
        .is_some_and(|s| !s.is_empty());

    if profile.anonymous {
        if has_ak || has_sk || has_st {
            return Err(AppError::invalid_credentials(
                "Anonymous profile cannot specify access_key_id, secret_access_key, or session_token.",
            ));
        }
    } else if has_ak != has_sk {
        return Err(AppError::invalid_credentials(
            "Incomplete credentials: access_key_id and secret_access_key must both be provided.",
        ));
    } else if !has_ak && !has_sk {
        return Err(AppError::invalid_credentials(
            "Non-anonymous profile requires access_key_id and secret_access_key.",
        ));
    }

    if let Some(ref endpoint) = profile.endpoint_url {
        validate_endpoint_ssrf_static(endpoint, security)?;
    }

    if let Some(ref ca_path) = profile.ca_bundle_path {
        validate_ca_bundle(ca_path)?;
    }

    if let Some(ref root_prefix) = profile.root_prefix {
        validate_root_prefix(root_prefix)?;
    }

    if !(1..=120).contains(&profile.connect_timeout_secs) {
        return Err(AppError::validation(
            "connect_timeout_secs must be between 1 and 120.",
        ));
    }
    if !(1..=600).contains(&profile.read_timeout_secs) {
        return Err(AppError::validation(
            "read_timeout_secs must be between 1 and 600.",
        ));
    }
    if profile.max_retries > 10 {
        return Err(AppError::validation("max_retries must be <= 10."));
    }
    if !(60..=604_800).contains(&profile.presign_ttl_secs) {
        return Err(AppError::validation(
            "presign_ttl_secs must be between 60 and 604800.",
        ));
    }

    Ok(())
}

/// Performs static URL syntax and SSRF validation without DNS resolution.
pub fn validate_endpoint_ssrf_static(
    endpoint: &str,
    security: &SecurityConfig,
) -> Result<Url, AppError> {
    let url = Url::parse(endpoint).map_err(|err| {
        AppError::validation(format!("Invalid S3 endpoint_url '{endpoint}': {err}"))
    })?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(AppError::ssrf_blocked(format!(
            "Endpoint '{endpoint}' must use http or https scheme."
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::ssrf_blocked(
            "Endpoint URL must not embed userinfo credentials.",
        ));
    }
    let host = url
        .host()
        .ok_or_else(|| AppError::validation("Endpoint URL is missing a hostname."))?;

    match host {
        Host::Ipv4(v4) => check_ip_against_policy(IpAddr::V4(v4), security)?,
        Host::Ipv6(v6) => check_ip_against_policy(IpAddr::V6(v6), security)?,
        Host::Domain(domain) => {
            let lower = domain.to_ascii_lowercase();
            if !security.allow_metadata_ip
                && (lower == "metadata.google.internal" || lower == "169.254.169.254")
            {
                return Err(AppError::ssrf_blocked(format!(
                    "Endpoint host '{domain}' is blocked by metadata SSRF policy."
                )));
            }
            if !security.allow_private_endpoints
                && (lower == "localhost" || lower.ends_with(".localhost"))
            {
                return Err(AppError::ssrf_blocked(format!(
                    "Private host '{domain}' is blocked because allow_private_endpoints is false."
                )));
            }
        }
    }
    Ok(url)
}

/// Resolves endpoint DNS and validates every resolved IP address against SSRF rules.
pub async fn validate_endpoint_ssrf_async(
    endpoint: &str,
    security: &SecurityConfig,
) -> Result<(), AppError> {
    let url = validate_endpoint_ssrf_static(endpoint, security)?;
    let Some(host_str) = url.host_str() else {
        return Err(AppError::validation("Endpoint URL is missing a host."));
    };
    let port = url.port_or_known_default().unwrap_or(443);

    if let Ok(ip) = host_str.parse::<IpAddr>() {
        return check_ip_against_policy(ip, security);
    }

    let addrs = lookup_host((host_str, port)).await.map_err(|err| {
        AppError::s3_unreachable(format!(
            "Failed to resolve endpoint host '{host_str}': {err}"
        ))
    })?;

    for addr in addrs {
        check_ip_against_policy(addr.ip(), security)?;
    }
    Ok(())
}

fn check_ip_against_policy(ip: IpAddr, security: &SecurityConfig) -> Result<(), AppError> {
    let normalized = match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };

    if !security.allow_metadata_ip && is_metadata_ip(normalized) {
        return Err(AppError::ssrf_blocked(format!(
            "Endpoint IP '{normalized}' is blocked because allow_metadata_ip is false."
        )));
    }
    if !security.allow_private_endpoints && is_non_public_ip(normalized) {
        return Err(AppError::ssrf_blocked(format!(
            "Endpoint IP '{normalized}' is blocked because allow_private_endpoints is false."
        )));
    }
    Ok(())
}

fn is_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4 == Ipv4Addr::new(169, 254, 169, 254)
                || v4 == Ipv4Addr::new(169, 254, 170, 2)
                || v4 == Ipv4Addr::new(100, 100, 100, 200)
        }
        IpAddr::V6(v6) => v6 == "fd00:ec2::254".parse::<Ipv6Addr>().unwrap(),
    }
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || is_cgnat
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn validate_ca_bundle(path: &Path) -> Result<(), AppError> {
    if !path.is_file() {
        return Err(AppError::validation(format!(
            "ca_bundle_path '{}' does not exist or is not a file.",
            path.display()
        )));
    }
    let file = File::open(path).map_err(|err| {
        AppError::validation(format!(
            "Unable to open ca_bundle_path '{}': {err}",
            path.display()
        ))
    })?;
    let mut reader = BufReader::new(file);
    let certs: Vec<_> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| {
            AppError::validation(format!(
                "Invalid PEM certificate in ca_bundle_path '{}': {err}",
                path.display()
            ))
        })?;
    if certs.is_empty() {
        return Err(AppError::validation(format!(
            "ca_bundle_path '{}' contains no valid PEM certificates.",
            path.display()
        )));
    }
    Ok(())
}

fn validate_root_prefix(prefix: &str) -> Result<(), AppError> {
    if prefix.split('/').any(|seg| seg == "..") {
        return Err(AppError::validation(
            "root_prefix must not contain '..' traversal segments.",
        ));
    }
    Ok(())
}

fn resolve_string(
    cli_val: Option<String>,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
    env_key: &str,
    default_val: String,
) -> String {
    if let Some(v) = cli_val {
        return v;
    }
    if let Some(v) = non_empty_map_val(process_env, env_key) {
        return v.to_string();
    }
    if let Some(v) = non_empty_map_val(dotenv_map, env_key) {
        return v.to_string();
    }
    default_val
}

fn resolve_parsed<T>(
    cli_val: Option<T>,
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
    env_key: &str,
    default_val: T,
    parser: impl Fn(&str) -> Result<T, String>,
) -> Result<T, AppError> {
    if let Some(v) = cli_val {
        return Ok(v);
    }
    if let Some(raw) = non_empty_map_val(process_env, env_key) {
        return parser(raw).map_err(|err| {
            AppError::config_invalid(format!("Invalid env var {env_key}='{raw}': {err}"))
        });
    }
    if let Some(raw) = non_empty_map_val(dotenv_map, env_key) {
        return parser(raw).map_err(|err| {
            AppError::config_invalid(format!("Invalid dotenv entry {env_key}='{raw}': {err}"))
        });
    }
    Ok(default_val)
}

fn resolve_s3_value<T>(
    cli_val: Option<T>,
    s3nav_key: &str,
    aws_fallback_keys: &[&str],
    process_env: &HashMap<String, String>,
    dotenv_map: &HashMap<String, String>,
    parser: impl Fn(&str) -> Result<T, String>,
) -> Result<Option<(T, ConfigSource)>, AppError> {
    if let Some(v) = cli_val {
        return Ok(Some((v, ConfigSource::Cli)));
    }
    if let Some(raw) = non_empty_map_val(process_env, s3nav_key) {
        let parsed = parser(raw).map_err(|err| {
            AppError::config_invalid(format!("Invalid env var {s3nav_key}: {err}"))
        })?;
        return Ok(Some((parsed, ConfigSource::Env)));
    }
    for aws_key in aws_fallback_keys {
        if let Some(raw) = non_empty_map_val(process_env, aws_key) {
            let parsed = parser(raw).map_err(|err| {
                AppError::config_invalid(format!("Invalid env var {aws_key}: {err}"))
            })?;
            return Ok(Some((parsed, ConfigSource::Env)));
        }
    }
    if let Some(raw) = non_empty_map_val(dotenv_map, s3nav_key) {
        let parsed = parser(raw).map_err(|err| {
            AppError::config_invalid(format!("Invalid dotenv entry {s3nav_key}: {err}"))
        })?;
        return Ok(Some((parsed, ConfigSource::Dotenv)));
    }
    for aws_key in aws_fallback_keys {
        if let Some(raw) = non_empty_map_val(dotenv_map, aws_key) {
            let parsed = parser(raw).map_err(|err| {
                AppError::config_invalid(format!("Invalid dotenv entry {aws_key}: {err}"))
            })?;
            return Ok(Some((parsed, ConfigSource::Dotenv)));
        }
    }
    Ok(None)
}

fn non_empty_map_val<'a>(map: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    map.get(key)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn parse_from_str<T>(raw: &str) -> Result<T, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    raw.trim().parse::<T>().map_err(|e| e.to_string())
}

fn parse_bool_str(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("expected boolean, got '{other}'")),
    }
}
