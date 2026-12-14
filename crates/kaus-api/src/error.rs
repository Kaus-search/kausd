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
        KausError::QueryNotFound(_) => "query_not_found",
        KausError::VersionConflict { .. } => "version_conflict",
        KausError::AlreadyExists(_) => "already_exists",
        KausError::BadRequest(_) => "bad_request",
        KausError::Schema(_) => "schema",
        KausError::Expr(_) => "expr",
        KausError::Query(_) => "query",
        KausError::Timeout(_) => "timeout",
        KausError::Storage(_) => "storage",
        KausError::Internal(_) => "internal",
        KausError::Unauthenticated(_) => "unauthenticated",
        KausError::Forbidden(_) => "forbidden",
        KausError::TooCostly(_) => "too_costly",
        KausError::TooManyRequests(_) => "too_many_requests",
        KausError::NotLeader(_) => "not_leader",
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

    /// The error another node gave, carried back to the caller.
    ///
    /// The caller asked this cluster a question and the answer is the
    /// answer, whichever node produced it, so the peer's message is passed
    /// through word for word and its status is preserved by picking the
    /// variant that carries the same one. Wrapping it in an internal error
    /// instead would turn the peer's "no such index" into this node's
    /// "something went wrong", which is strictly less true.
    pub fn from_peer(status: StatusCode, body: &[u8]) -> Self {
        let parsed = serde_json::from_slice::<ErrorBody>(body).ok();
        let etype = parsed.as_ref().map(|b| b.error.etype.as_str());
        // A peer that refused the write because its leadership was superseded
        // has to come back as that and not as `already_exists`: 409 is shared
        // by both, but the two tell a client to do opposite things -- one to
        // re-read the document, one to send the write to another node.
        if status.as_u16() == 409 && etype == Some("not_leader") {
            return ApiError(KausError::NotLeader(
                parsed.expect("etype came from it").error.message,
            ));
        }
        let message = parsed
            .map(|b| b.error.message)
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
        ApiError(match status.as_u16() {
            404 => KausError::IndexNotFound(message),
            409 => KausError::AlreadyExists(message),
            400 => KausError::BadRequest(message),
            // `Timeout` carries a number of milliseconds and not a message,
            // so a peer's timeout keeps its wording as an internal error
            // rather than losing it to a made-up duration.
            _ => KausError::Internal(message),
        })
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
