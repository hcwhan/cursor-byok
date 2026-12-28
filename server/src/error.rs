//! Defines the server-wide error type and error conversions.
use crate::model::ErrorTextRedactor;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("provider error: {0}")]
    Provider(String),
    #[error("provider error: {message}")]
    ProviderRedacted {
        message: String,
        retryable: bool,
        retry_with_compaction: bool,
    },
    #[error("provider refusal: {0}")]
    ProviderRefusal(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("run was cancelled")]
    Cancelled,
    #[error("run not found: {0}")]
    RunNotFound(String),
    #[error("BidiAppend route wait timed out for request {request_id} (seqno {seqno})")]
    RouteWaitTimeout { request_id: String, seqno: i64 },
    #[error("Cursor RunSSE did not receive its first BidiAppend for request {0}. Retry or resume the conversation.")]
    RunSseWaitTimeout(String),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("database migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error(
        "database migration stage '{stage}' timed out after {timeout_seconds} seconds; close other Cursor BYOK processes and try again"
    )]
    MigrationTimeout { stage: String, timeout_seconds: u64 },
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("protobuf decode error: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("protobuf encode error: {0}")]
    Encode(#[from] prost::EncodeError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    pub(crate) fn redact_with(self, redactor: &ErrorTextRedactor) -> Self {
        match self {
            Self::Config(message) => Self::Config(redactor.redact(&message)),
            Self::Protocol(message) => Self::Protocol(redactor.redact(&message)),
            Self::Provider(message) => Self::Provider(redactor.redact(&message)),
            Self::ProviderRefusal(message) => Self::ProviderRefusal(redactor.redact(&message)),
            Self::Store(message) => Self::Store(redactor.redact(&message)),
            Self::RunNotFound(request_id) => Self::RunNotFound(redactor.redact(&request_id)),
            Self::Http(error) => Self::Provider(redactor.redact(&error.to_string())),
            other => other,
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let message = ErrorTextRedactor::default().redact(&self.to_string());
        let status = match self {
            Self::Config(_) | Self::Protocol(_) | Self::Decode(_) | Self::Json(_) => {
                StatusCode::BAD_REQUEST
            }
            Self::RunNotFound(_) => StatusCode::NOT_FOUND,
            Self::RouteWaitTimeout { .. } | Self::RunSseWaitTimeout(_) => {
                StatusCode::GATEWAY_TIMEOUT
            }
            Self::Provider(_)
            | Self::ProviderRedacted { .. }
            | Self::ProviderRefusal(_)
            | Self::Http(_) => StatusCode::BAD_GATEWAY,
            Self::Cancelled => StatusCode::CONFLICT,
            Self::Store(_)
            | Self::Database(_)
            | Self::Migration(_)
            | Self::MigrationTimeout { .. }
            | Self::Encode(_)
            | Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        // 所有回给 UI 的错误统一落日志,否则失败原因只出现在前端提示里。
        tracing::warn!(%status, error = %message, "request failed");
        let code = match status {
            StatusCode::BAD_REQUEST => "invalid_argument",
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::CONFLICT => "aborted",
            StatusCode::BAD_GATEWAY => "unavailable",
            StatusCode::GATEWAY_TIMEOUT => "deadline_exceeded",
            _ => "internal",
        };
        (
            status,
            Json(serde_json::json!({ "code": code, "message": message })),
        )
            .into_response()
    }
}
