use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use crate::config::loader::{LoadedConfig, materialize_profiles, validate_stored_profile};
use crate::config::model::{
    AdhocTestProfileRequest, CreateProfileRequest, EffectiveProfile, FileConfig, GlobalConfig,
    ProfileListResponse, ProfileResponse, ProfileSource, S3OverrideLayer, SecretString,
    SecurityConfig, StoredProfile, UpdateProfileRequest, default_region, slugify_profile_id,
};
use crate::error::AppError;

#[derive(Debug)]
struct RegistryState {
    file_config: FileConfig,
    default_profile_id: Option<String>,
    profiles: Vec<EffectiveProfile>,
    overrides: S3OverrideLayer,
    revision_counter: u64,
}

/// Thread-safe profile registry backed by atomic `0600` `config.toml` persistence.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    global: GlobalConfig,
    state: Arc<RwLock<RegistryState>>,
    write_mutex: Arc<Mutex<()>>,
}

impl ConfigStore {
    pub fn from_loaded(loaded: LoadedConfig) -> Self {
        let max_rev = loaded
            .profiles
            .iter()
            .map(|p| p.revision)
            .max()
            .unwrap_or(1);
        Self {
            global: loaded.global,
            state: Arc::new(RwLock::new(RegistryState {
                file_config: loaded.file_config,
                default_profile_id: loaded.default_profile_id,
                profiles: loaded.profiles,
                overrides: loaded.overrides,
                revision_counter: max_rev,
            })),
            write_mutex: Arc::new(Mutex::new(())),
        }
    }

    pub fn global(&self) -> &GlobalConfig {
        &self.global
    }

    pub fn config_path(&self) -> &Path {
        &self.global.config_path
    }

    /// Checks whether `config_path` (or its parent directory if the file does not exist yet) is writable.
    pub fn is_config_writable(&self) -> bool {
        let path = &self.global.config_path;
        if path.exists() {
            return OpenOptions::new().write(true).open(path).is_ok();
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if parent.exists() {
            let probe = parent.join(format!(".s3nav-write-probe-{}", Uuid::new_v4()));
            if OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&probe)
                .is_ok()
            {
                let _ = std::fs::remove_file(&probe);
                return true;
            }
            return false;
        }
        true
    }

    pub async fn default_profile_id(&self) -> Option<String> {
        self.state.read().await.default_profile_id.clone()
    }

    pub async fn list_profiles(&self) -> ProfileListResponse {
        let guard = self.state.read().await;
        let def = guard.default_profile_id.clone();
        let profiles = guard
            .profiles
            .iter()
            .map(|p| p.to_response(def.as_deref() == Some(p.stored.id.as_str())))
            .collect();
        ProfileListResponse {
            default_profile_id: def,
            profiles,
        }
    }

    pub async fn get_profile_response(
        &self,
        profile_id: &str,
    ) -> Result<ProfileResponse, AppError> {
        let guard = self.state.read().await;
        let def = guard.default_profile_id.as_deref();
        let found = guard
            .profiles
            .iter()
            .find(|p| p.stored.id == profile_id)
            .ok_or_else(|| AppError::profile_not_found(profile_id))?;
        Ok(found.to_response(def == Some(found.stored.id.as_str())))
    }

    pub async fn get_effective_profile(
        &self,
        profile_id: &str,
    ) -> Result<EffectiveProfile, AppError> {
        let guard = self.state.read().await;
        guard
            .profiles
            .iter()
            .find(|p| p.stored.id == profile_id)
            .cloned()
            .ok_or_else(|| AppError::profile_not_found(profile_id))
    }

    /// Creates a new profile and atomically persists `config.toml` with mode `0600`.
    pub async fn create_profile(
        &self,
        req: CreateProfileRequest,
    ) -> Result<ProfileResponse, AppError> {
        let _write_lock = self.write_mutex.lock().await;
        let mut guard = self.state.write().await;

        let base_id = req
            .id
            .as_deref()
            .map(slugify_profile_id)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| slugify_profile_id(&req.name));
        let id = if base_id.is_empty() {
            format!("profile-{}", &Uuid::new_v4().to_string()[..8])
        } else {
            base_id
        };

        if guard.file_config.profiles.iter().any(|p| p.id == id) {
            return Err(AppError::profile_conflict(format!(
                "Profile with id '{id}' already exists."
            )));
        }

        let endpoint_url = normalize_opt_string(req.endpoint_url);
        let region = req
            .region
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(default_region);

        let stored = StoredProfile {
            id: id.clone(),
            name: req.name.trim().to_string(),
            endpoint_url,
            region,
            anonymous: req.anonymous,
            access_key_id: normalize_opt_string(req.access_key_id),
            secret_access_key: normalize_opt_secret(req.secret_access_key),
            session_token: normalize_opt_secret(req.session_token),
            force_path_style: req.force_path_style,
            request_checksum_calculation: req.request_checksum_calculation,
            response_checksum_validation: req.response_checksum_validation,
            ca_bundle_path: normalize_opt_string(req.ca_bundle_path).map(PathBuf::from),
            allow_insecure_tls: req.allow_insecure_tls,
            root_prefix: normalize_opt_string(req.root_prefix),
            default_bucket: normalize_opt_string(req.default_bucket),
            connect_timeout_secs: req.connect_timeout_secs,
            read_timeout_secs: req.read_timeout_secs,
            max_retries: req.max_retries,
            presign_ttl_secs: req.presign_ttl_secs,
        };

        validate_stored_profile(&stored, &self.global.security)?;

        let mut next_file = guard.file_config.clone();
        next_file.profiles.push(stored);
        if req.set_as_default || next_file.default_profile.is_none() {
            next_file.default_profile = Some(id.clone());
        }

        persist_file_config_atomic(&self.global.config_path, &next_file)?;

        guard.revision_counter += 1;
        let rev = guard.revision_counter;
        rebuild_effective_profiles(&mut guard, next_file, &self.global.security, rev, Some(&id))?;

        let def = guard.default_profile_id.as_deref();
        let created = guard
            .profiles
            .iter()
            .find(|p| p.stored.id == id)
            .ok_or_else(|| AppError::internal("Created profile missing after rebuild."))?;
        Ok(created.to_response(def == Some(id.as_str())))
    }

    /// Updates an existing persisted profile; omitted (`None`) secrets preserve existing values.
    pub async fn update_profile(
        &self,
        profile_id: &str,
        req: UpdateProfileRequest,
    ) -> Result<ProfileResponse, AppError> {
        let _write_lock = self.write_mutex.lock().await;
        let mut guard = self.state.write().await;

        let idx = guard
            .file_config
            .profiles
            .iter()
            .position(|p| p.id == profile_id)
            .ok_or_else(|| {
                if guard
                    .profiles
                    .iter()
                    .any(|p| p.stored.id == profile_id && !p.writable)
                {
                    AppError::validation(format!(
                        "Runtime override profile '{profile_id}' is read-only; create a saved profile to persist changes."
                    ))
                } else {
                    AppError::profile_not_found(profile_id)
                }
            })?;

        let existing = &guard.file_config.profiles[idx];
        let secret_access_key = match req.secret_access_key {
            None => existing.secret_access_key.clone(),
            Some(s) if s.is_empty() => None,
            Some(s) => Some(SecretString::new(s)),
        };
        let session_token = match req.session_token {
            None => existing.session_token.clone(),
            Some(s) if s.is_empty() => None,
            Some(s) => Some(SecretString::new(s)),
        };

        let region = req
            .region
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| existing.region.clone());

        let updated = StoredProfile {
            id: existing.id.clone(),
            name: req.name.trim().to_string(),
            endpoint_url: normalize_opt_string(req.endpoint_url),
            region,
            anonymous: req.anonymous,
            access_key_id: normalize_opt_string(req.access_key_id),
            secret_access_key,
            session_token,
            force_path_style: req.force_path_style,
            request_checksum_calculation: req.request_checksum_calculation,
            response_checksum_validation: req.response_checksum_validation,
            ca_bundle_path: normalize_opt_string(req.ca_bundle_path).map(PathBuf::from),
            allow_insecure_tls: req.allow_insecure_tls,
            root_prefix: normalize_opt_string(req.root_prefix),
            default_bucket: normalize_opt_string(req.default_bucket),
            connect_timeout_secs: req.connect_timeout_secs,
            read_timeout_secs: req.read_timeout_secs,
            max_retries: req.max_retries,
            presign_ttl_secs: req.presign_ttl_secs,
        };

        validate_stored_profile(&updated, &self.global.security)?;

        let mut next_file = guard.file_config.clone();
        next_file.profiles[idx] = updated;
        if req.set_as_default == Some(true) {
            next_file.default_profile = Some(profile_id.to_string());
        }

        persist_file_config_atomic(&self.global.config_path, &next_file)?;

        guard.revision_counter += 1;
        let rev = guard.revision_counter;
        rebuild_effective_profiles(
            &mut guard,
            next_file,
            &self.global.security,
            rev,
            Some(profile_id),
        )?;

        let def = guard.default_profile_id.as_deref();
        let entry = guard
            .profiles
            .iter()
            .find(|p| p.stored.id == profile_id)
            .ok_or_else(|| AppError::profile_not_found(profile_id))?;
        Ok(entry.to_response(def == Some(profile_id)))
    }

    pub async fn delete_profile(&self, profile_id: &str) -> Result<(), AppError> {
        let _write_lock = self.write_mutex.lock().await;
        let mut guard = self.state.write().await;

        let idx = guard
            .file_config
            .profiles
            .iter()
            .position(|p| p.id == profile_id)
            .ok_or_else(|| {
                if guard
                    .profiles
                    .iter()
                    .any(|p| p.stored.id == profile_id && !p.writable)
                {
                    AppError::validation(format!(
                        "Runtime override profile '{profile_id}' cannot be deleted."
                    ))
                } else {
                    AppError::profile_not_found(profile_id)
                }
            })?;

        let mut next_file = guard.file_config.clone();
        next_file.profiles.remove(idx);
        if next_file.default_profile.as_deref() == Some(profile_id) {
            next_file.default_profile = next_file.profiles.first().map(|p| p.id.clone());
        }

        persist_file_config_atomic(&self.global.config_path, &next_file)?;

        guard.revision_counter += 1;
        let rev = guard.revision_counter;
        rebuild_effective_profiles(&mut guard, next_file, &self.global.security, rev, None)?;
        Ok(())
    }

    pub async fn set_default_profile(&self, profile_id: &str) -> Result<ProfileResponse, AppError> {
        let _write_lock = self.write_mutex.lock().await;
        let mut guard = self.state.write().await;

        if !guard
            .file_config
            .profiles
            .iter()
            .any(|p| p.id == profile_id)
        {
            if guard
                .profiles
                .iter()
                .any(|p| p.stored.id == profile_id && !p.writable)
            {
                return Err(AppError::validation(format!(
                    "Runtime override profile '{profile_id}' is not persisted in config.toml."
                )));
            }
            return Err(AppError::profile_not_found(profile_id));
        }

        let mut next_file = guard.file_config.clone();
        next_file.default_profile = Some(profile_id.to_string());
        persist_file_config_atomic(&self.global.config_path, &next_file)?;

        guard.revision_counter += 1;
        let rev = guard.revision_counter;
        rebuild_effective_profiles(
            &mut guard,
            next_file,
            &self.global.security,
            rev,
            Some(profile_id),
        )?;

        let entry = guard
            .profiles
            .iter()
            .find(|p| p.stored.id == profile_id)
            .ok_or_else(|| AppError::profile_not_found(profile_id))?;
        Ok(entry.to_response(true))
    }

    /// Resolves an unsaved ad-hoc profile payload, optionally inheriting stored secret/token.
    pub async fn resolve_adhoc_profile(
        &self,
        req: AdhocTestProfileRequest,
    ) -> Result<EffectiveProfile, AppError> {
        let guard = self.state.read().await;
        let reused = match req.reuse_secret_from_profile_id.as_deref() {
            Some(pid) => Some(
                guard
                    .profiles
                    .iter()
                    .find(|p| p.stored.id == pid)
                    .ok_or_else(|| AppError::profile_not_found(pid))?
                    .stored
                    .clone(),
            ),
            None => None,
        };

        let secret_access_key = match req.secret_access_key {
            Some(s) if !s.is_empty() => Some(SecretString::new(s)),
            Some(_) => None,
            None => reused.as_ref().and_then(|p| p.secret_access_key.clone()),
        };

        let session_token = match req.session_token {
            Some(s) if !s.is_empty() => Some(SecretString::new(s)),
            Some(_) => None,
            None => reused.as_ref().and_then(|p| p.session_token.clone()),
        };

        let region = req
            .region
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| reused.as_ref().map(|p| p.region.clone()))
            .unwrap_or_else(default_region);

        let stored = StoredProfile {
            id: "adhoc-test".to_string(),
            name: "Ad-hoc Connection Test".to_string(),
            endpoint_url: normalize_opt_string(req.endpoint_url),
            region,
            anonymous: req.anonymous,
            access_key_id: normalize_opt_string(req.access_key_id),
            secret_access_key,
            session_token,
            force_path_style: req.force_path_style,
            request_checksum_calculation: req.request_checksum_calculation,
            response_checksum_validation: req.response_checksum_validation,
            ca_bundle_path: normalize_opt_string(req.ca_bundle_path).map(PathBuf::from),
            allow_insecure_tls: req.allow_insecure_tls,
            root_prefix: normalize_opt_string(req.root_prefix),
            default_bucket: normalize_opt_string(req.default_bucket),
            connect_timeout_secs: req.connect_timeout_secs,
            read_timeout_secs: req.read_timeout_secs,
            max_retries: req.max_retries,
            presign_ttl_secs: req.presign_ttl_secs,
        };

        validate_stored_profile(&stored, &self.global.security)?;

        Ok(EffectiveProfile {
            stored,
            revision: 0,
            source: ProfileSource::RuntimeOverride,
            writable: false,
            overridden_fields: HashMap::new(),
        })
    }
}

fn rebuild_effective_profiles(
    guard: &mut RegistryState,
    next_file: FileConfig,
    security: &SecurityConfig,
    new_revision: u64,
    bumped_id: Option<&str>,
) -> Result<(), AppError> {
    let prev_revisions: HashMap<String, u64> = guard
        .profiles
        .iter()
        .map(|p| (p.stored.id.clone(), p.revision))
        .collect();

    let (mut rebuilt, default_id) = materialize_profiles(&next_file, &guard.overrides, security)?;
    for p in &mut rebuilt {
        p.revision = if bumped_id == Some(p.stored.id.as_str()) {
            new_revision
        } else {
            prev_revisions
                .get(&p.stored.id)
                .copied()
                .unwrap_or(new_revision)
        };
    }

    guard.file_config = next_file;
    guard.default_profile_id = default_id;
    guard.profiles = rebuilt;
    Ok(())
}

/// Atomically persists `FileConfig` to `config_path` with `0600` permissions via temp+fsync+rename.
pub fn persist_file_config_atomic(
    config_path: &Path,
    file_config: &FileConfig,
) -> Result<(), AppError> {
    let parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|err| {
        AppError::internal(format!(
            "Failed to create parent directory '{}': {err}",
            parent.display()
        ))
    })?;

    let rendered = toml::to_string_pretty(file_config)
        .map_err(|err| AppError::internal(format!("Failed to serialize config.toml: {err}")))?;

    let tmp_path = parent.join(format!(".config.toml.tmp.{}", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(rendered.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AppError::internal(format!(
            "Failed to write temporary config file '{}': {err}",
            tmp_path.display()
        )));
    }

    if let Err(err) = std::fs::rename(&tmp_path, config_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AppError::internal(format!(
            "Failed to atomically replace config file '{}': {err}",
            config_path.display()
        )));
    }

    Ok(())
}

fn normalize_opt_string(input: Option<String>) -> Option<String> {
    input
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn normalize_opt_secret(input: Option<String>) -> Option<SecretString> {
    input.filter(|s| !s.is_empty()).map(SecretString::new)
}
