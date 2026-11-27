use std::ops::Deref;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use utoipa::ToSchema;

/// Canonical machine-readable error codes returned by the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    ConfigInvalid,
    ConfigInvalidCredentials,
    ProfileNotFound,
    ProfileConflict,
    ValidationError,
    S3AccessDenied,
    S3NotFound,
    S3Conflict,
    S3Timeout,
    S3Unreachable,
    S3InvalidRange,
    SsrfBlocked,
    MediaUnsupported,
    MediaTooLarge,
    FfmpegUnavailable,
    InternalError,
}

/// Detailed body nested inside [`ErrorEnvelope`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub request_id: String,
}

/// Standard JSON error envelope returned for all non-2xx API responses.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

/// Inner payload for [`AppError`], kept boxed so `Result<T, AppError>` remains compact.
#[derive(Debug)]
pub struct AppErrorInner {
    pub status: StatusCode,
    pub code: ErrorCode,
    pub message: String,
    pub action: Option<String>,
    pub resource: Option<String>,
    pub details: Option<Value>,
    pub request_id: Option<String>,
}

/// Application error type mapping domain/config/S3 errors into HTTP responses.
#[derive(Debug, Error)]
#[error("{}", self.0.message)]
pub struct AppError(Box<AppErrorInner>);

impl Deref for AppError {
    type Target = AppErrorInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AppError {
    /// Constructs an [`AppError`] with explicit HTTP status, code, and safe message.
    pub fn new(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Self {
        Self(Box::new(AppErrorInner {
            status,
            code,
            message: message.into(),
            action: None,
            resource: None,
            details: None,
            request_id: None,
        }))
    }

    pub fn with_action(mut self, action: impl Into<String>) -> Self {
        self.0.action = Some(action.into());
        self
    }

    pub fn with_resource(mut self, resource: impl Into<String>) -> Self {
        self.0.resource = Some(resource.into());
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.0.details = Some(details);
        self
    }

    pub fn config_invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, ErrorCode::ConfigInvalid, message)
    }

    pub fn invalid_credentials(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ConfigInvalidCredentials,
            message,
        )
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationError,
            message,
        )
    }

    pub fn profile_not_found(profile_id: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            ErrorCode::ProfileNotFound,
            format!("Profile '{profile_id}' was not found."),
        )
        .with_resource(format!("profile:{profile_id}"))
    }

    pub fn profile_conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, ErrorCode::ProfileConflict, message)
    }

    pub fn ssrf_blocked(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::SsrfBlocked,
            message,
        )
    }

    pub fn s3_access_denied(
        action: impl Into<String>,
        resource: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(StatusCode::FORBIDDEN, ErrorCode::S3AccessDenied, message)
            .with_action(action)
            .with_resource(resource)
    }

    pub fn s3_not_found(resource: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, ErrorCode::S3NotFound, message).with_resource(resource)
    }

    pub fn s3_conflict(resource: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, ErrorCode::S3Conflict, message).with_resource(resource)
    }

    pub fn s3_invalid_range(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            ErrorCode::S3InvalidRange,
            message,
        )
    }

    pub fn s3_timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, ErrorCode::S3Timeout, message)
    }

    pub fn s3_unreachable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, ErrorCode::S3Unreachable, message)
    }

    pub fn media_unsupported(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ErrorCode::MediaUnsupported,
            message,
        )
    }

    pub fn media_too_large(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::MediaTooLarge,
            message,
        )
    }

    pub fn ffmpeg_unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::FfmpegUnavailable,
            message,
        )
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::InternalError,
            message,
        )
    }

    pub fn to_envelope(&self, request_id: String) -> ErrorEnvelope {
        ErrorEnvelope {
            error: ErrorBody {
                code: self.0.code,
                message: self.0.message.clone(),
                status: self.0.status.as_u16(),
                action: self.0.action.clone(),
                resource: self.0.resource.clone(),
                details: self.0.details.clone(),
                request_id,
            },
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let req_id = self.0.request_id.clone().unwrap_or_default();
        let envelope = self.to_envelope(req_id);
        (self.0.status, Json(envelope)).into_response()
    }
}
