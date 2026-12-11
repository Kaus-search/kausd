//! The one error body the API ever returns.
//!
//! `{"error": {"type": "...", "message": "..."}}`, with the status taken from
//! [`KausError::status_code`]. The mapping from error to status lives in
//! `kaus-core` and is never re-derived here.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kaus_core::KausError;
use serde::{Deserialize, Serialize};

/// Machine-readable discriminant for a `KausError`. Stable: clients switch on it.
pub fn error_type(e: &KausError) -> &'static str {
    match e {
        KausError::IndexNotFound(_) => "index_not_found",
        KausError::DocNotFound(_) => "doc_not_found",
        KausError::VersionConflict { .. } => "version_conflict",
        KausError::AlreadyExists(_) => "already_exists",
        KausError::BadRequest(_) => "bad_request",
        KausError::Schema(_) => "schema",
        KausError::Expr(_) => "expr",
        KausError::Query(_) => "query",
        KausError::Timeout(_) => "timeout",
        KausError::Storage(_) => "storage",
        KausError::Internal(_) => "internal",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorDetail {
    #[serde(rename = "type")]
    pub etype: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

impl ErrorBody {
    pub fn of(e: &KausError) -> Self {
        ErrorBody {
            error: ErrorDetail {
                etype: error_type(e).to_string(),
                message: e.to_string(),
            },
        }
    }
}

/// Newtype so `KausError` can be returned straight out of a handler.
#[derive(Debug)]
pub struct ApiError(pub KausError);

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        ApiError(KausError::BadRequest(msg.into()))
    }

    pub fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.0.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    pub fn body(&self) -> ErrorBody {
        ErrorBody::of(&self.0)
    }
}

impl From<KausError> for ApiError {
    fn from(e: KausError) -> Self {
        ApiError(e)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError(KausError::from(e))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        if status.is_server_error() {
            tracing::error!(error = %self.0, "request failed");
        } else {
            tracing::debug!(error = %self.0, "request rejected");
        }
        (status, Json(self.body())).into_response()
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;

/// Rejections from axum's own extractors (malformed JSON, missing body, bad
/// path segment) must come back in the same envelope as everything else.
pub fn rejection(msg: impl std::fmt::Display) -> ApiError {
    ApiError(KausError::BadRequest(msg.to_string()))
}
