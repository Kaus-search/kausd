//! One error type across the engine.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, KausError>;

#[derive(Debug, Error)]
pub enum KausError {
    #[error("index not found: {0}")]
    IndexNotFound(String),
    #[error("document not found: {0}")]
    DocNotFound(String),
    #[error("version conflict on {id}: expected {expected}, found {actual}")]
    VersionConflict {
        id: String,
        expected: u64,
        actual: u64,
    },
    #[error("document already exists: {0}")]
    AlreadyExists(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("schema error: {0}")]
    Schema(String),
    #[error("expression error: {0}")]
    Expr(String),
    #[error("query error: {0}")]
    Query(String),
    #[error("request timed out after {0}ms")]
    Timeout(u64),
    #[error("storage: {0}")]
    Storage(String),
    #[error("internal: {0}")]
    Internal(String),
    /// No credentials, or credentials that did not verify. The message is
    /// deliberately the same whichever it was: telling a caller that the user
    /// exists but the password is wrong is the first half of a password
    /// attack done for them.
    #[error("{0}")]
    Unauthenticated(String),
    /// Authenticated, and not permitted.
    #[error("{0}")]
    Forbidden(String),
    /// The request asks for more than this server will spend on it.
    #[error("{0}")]
    TooCostly(String),
    /// Too many requests from this caller.
    #[error("{0}")]
    TooManyRequests(String),
}

impl KausError {
    /// HTTP status this maps to. The API layer uses this; nothing else should
    /// re-derive the mapping.
    pub fn status_code(&self) -> u16 {
        match self {
            KausError::IndexNotFound(_) | KausError::DocNotFound(_) => 404,
            KausError::VersionConflict { .. } | KausError::AlreadyExists(_) => 409,
            KausError::BadRequest(_)
            | KausError::Schema(_)
            | KausError::Expr(_)
            | KausError::Query(_) => 400,
            KausError::Unauthenticated(_) => 401,
            KausError::Forbidden(_) => 403,
            // 400, because the request itself is the problem and retrying it
            // unchanged will fail again: the client has to ask for less.
            // That is a different instruction from 429 below, which means
            // the same request would be fine later.
            KausError::TooCostly(_) => 400,
            KausError::TooManyRequests(_) => 429,
            KausError::Timeout(_) => 504,
            KausError::Storage(_) | KausError::Internal(_) => 500,
        }
    }
}

impl From<std::io::Error> for KausError {
    fn from(e: std::io::Error) -> Self {
        KausError::Storage(e.to_string())
    }
}

impl From<serde_json::Error> for KausError {
    fn from(e: serde_json::Error) -> Self {
        KausError::BadRequest(format!("json: {e}"))
    }
}
