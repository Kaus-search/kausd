//! The one error body the API ever returns.
//!
//! `{"error": {"type": "...", "message": "..."}}`, with the status taken from
//! [`WagonError::status_code`]. The mapping from error to status lives in
//! `wagon-core` and is never re-derived here.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use wagon_core::WagonError;

/// Machine-readable discriminant for a `WagonError`. Stable: clients switch on it.
pub fn error_type(e: &WagonError) -> &'static str {
    match e {
        WagonError::IndexNotFound(_) => "index_not_found",
        WagonError::DocNotFound(_) => "doc_not_found",
        WagonError::QueryNotFound(_) => "query_not_found",
        WagonError::VersionConflict { .. } => "version_conflict",
        WagonError::AlreadyExists(_) => "already_exists",
        WagonError::BadRequest(_) => "bad_request",
        WagonError::Schema(_) => "schema",
        WagonError::Expr(_) => "expr",
        WagonError::Query(_) => "query",
        WagonError::Timeout(_) => "timeout",
        WagonError::Storage(_) => "storage",
        WagonError::Internal(_) => "internal",
        WagonError::Unauthenticated(_) => "unauthenticated",
        WagonError::Forbidden(_) => "forbidden",
        WagonError::TooCostly(_) => "too_costly",
        WagonError::TooManyRequests(_) => "too_many_requests",
        WagonError::NotLeader(_) => "not_leader",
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
    pub fn of(e: &WagonError) -> Self {
        ErrorBody {
            error: ErrorDetail {
                etype: error_type(e).to_string(),
                message: e.to_string(),
            },
        }
    }
}

/// Newtype so `WagonError` can be returned straight out of a handler.
#[derive(Debug)]
pub struct ApiError(pub WagonError);

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        ApiError(WagonError::BadRequest(msg.into()))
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
            return ApiError(WagonError::NotLeader(
                parsed.expect("etype came from it").error.message,
            ));
        }
        let message = parsed
            .map(|b| b.error.message)
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
        ApiError(match status.as_u16() {
            404 => WagonError::IndexNotFound(message),
            409 => WagonError::AlreadyExists(message),
            400 => WagonError::BadRequest(message),
            // `Timeout` carries a number of milliseconds and not a message,
            // so a peer's timeout keeps its wording as an internal error
            // rather than losing it to a made-up duration.
            _ => WagonError::Internal(message),
        })
    }

    pub fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.0.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    pub fn body(&self) -> ErrorBody {
        ErrorBody::of(&self.0)
    }
}

impl From<WagonError> for ApiError {
    fn from(e: WagonError) -> Self {
        ApiError(e)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError(WagonError::from(e))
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
    ApiError(WagonError::BadRequest(msg.to_string()))
}
