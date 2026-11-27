pub mod api;
pub mod config;
pub mod error;
pub mod s3;
pub mod telemetry;

use std::sync::Arc;

use axum::Router;

use crate::config::{ConfigStore, LoadedConfig};
use crate::s3::S3ClientFactory;

/// Shared application state injected into Axum handlers.
#[derive(Clone, Debug)]
pub struct AppState {
    pub config: Arc<ConfigStore>,
    pub s3: Arc<S3ClientFactory>,
}

impl AppState {
    pub fn from_loaded(loaded: LoadedConfig) -> Self {
        let security = loaded.global.security.clone();
        let store = Arc::new(ConfigStore::from_loaded(loaded));
        let s3 = Arc::new(S3ClientFactory::new(security));
        Self { config: store, s3 }
    }
}

/// Constructs the complete HTTP router for runtime serving and integration tests.
pub fn build_app(state: AppState) -> Router {
    api::build_router(state)
}
