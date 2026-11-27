pub mod api;
pub mod config;
pub mod error;
pub mod media;
pub mod navigation;
pub mod permissions;
pub mod s3;
pub mod streaming;
pub mod telemetry;

use std::sync::Arc;

use axum::Router;

use crate::config::{ConfigStore, LoadedConfig};
use crate::media::MediaService;
use crate::navigation::NavigationService;
use crate::permissions::PermissionEngine;
use crate::s3::S3ClientFactory;
use crate::streaming::StreamingService;

/// Shared application state injected into Axum handlers.
#[derive(Clone, Debug)]
pub struct AppState {
    pub config: Arc<ConfigStore>,
    pub s3: Arc<S3ClientFactory>,
    pub permissions: Arc<PermissionEngine>,
    pub navigation: Arc<NavigationService>,
    pub media: Arc<MediaService>,
    pub streaming: Arc<StreamingService>,
}

impl AppState {
    pub fn from_loaded(loaded: LoadedConfig) -> Self {
        let security = loaded.global.security.clone();
        let cache = loaded.global.cache.clone();
        let media_cfg = loaded.global.media.clone();
        let store = Arc::new(ConfigStore::from_loaded(loaded));
        let s3 = Arc::new(S3ClientFactory::new(security.clone()));
        let permissions = Arc::new(PermissionEngine::new(
            s3.clone(),
            security.permissions_ttl_secs,
        ));
        let navigation = Arc::new(NavigationService::new(
            s3.clone(),
            permissions.clone(),
            cache.index_max_entries,
            cache.index_ttl_secs,
        ));
        let media = Arc::new(MediaService::new(
            s3.clone(),
            permissions.clone(),
            navigation.clone(),
            &cache,
            &media_cfg,
        ));
        let streaming = Arc::new(StreamingService::new(
            s3.clone(),
            permissions.clone(),
            navigation.clone(),
            media.range_proxy().clone(),
            media.ffmpeg_sem().clone(),
            &cache,
            &media_cfg,
        ));
        Self {
            config: store,
            s3,
            permissions,
            navigation,
            media,
            streaming,
        }
    }
}

/// Constructs the complete HTTP router for runtime serving and integration tests.
pub fn build_app(state: AppState) -> Router {
    api::build_router(state)
}
