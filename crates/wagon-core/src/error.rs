//! One error type across the engine.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, WagonError>;

#[derive(Debug, Error)]
pub enum WagonError {
    #[error("index not found: {0}")]
    IndexNotFound(String),
    #[error("document not found: {0}")]
    DocNotFound(String),
    /// No stored query by that name.
    ///
    /// Its own variant rather than a [`WagonError::DocNotFound`], which is
    /// what it used to be. Both are 404s, but they tell a client to do
    /// opposite things: a missing document means the id was wrong or the
    /// write has not landed, and retrying is reasonable; a missing named
    /// query means the template was never registered on this cluster, and
    /// retrying will never work. A client that cannot tell them apart from
    /// the error type has to match on the message, which is not a contract.
    #[error("named query not found: {0}")]
    QueryNotFound(String),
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
    /// This node's leadership of the shard was superseded, so the write it
    /// was given will not be applied by anyone.
    ///
    /// Distinct from every other 409 here, and deliberately so. The two that
    /// existed -- [`WagonError::VersionConflict`] and
    /// [`WagonError::AlreadyExists`] -- are both about a *document*, and a
    /// client that sees either re-reads the document and retries against the
    /// same node. That is exactly the wrong move: the document is not the
    /// problem and this node will refuse the retry just as it refused the
    /// first attempt. The instruction this carries is "send it somewhere
    /// else", which needs a discriminant of its own.
    #[error("{0}")]
    NotLeader(String),
}

impl WagonError {
    /// HTTP status this maps to. The API layer uses this; nothing else should
    /// re-derive the mapping.
    pub fn status_code(&self) -> u16 {
        match self {
            WagonError::IndexNotFound(_)
            | WagonError::DocNotFound(_)
            | WagonError::QueryNotFound(_) => 404,
            // 409, not 503. The request is well formed and must not change,
            // so 400 is wrong; this node did not malfunction, so 500 is
            // wrong; and "unavailable" would promise that waiting here helps,
            // when this node will refuse the write for as long as it holds
            // the epoch it holds. What actually happened is a conflict with
            // state that moved under the request -- the shard's leadership --
            // and the fix is to retry, unchanged, against the current leader.
            WagonError::VersionConflict { .. }
            | WagonError::AlreadyExists(_)
            | WagonError::NotLeader(_) => 409,
            WagonError::BadRequest(_)
            | WagonError::Schema(_)
            | WagonError::Expr(_)
            | WagonError::Query(_) => 400,
            WagonError::Unauthenticated(_) => 401,
            WagonError::Forbidden(_) => 403,
            // 400, because the request itself is the problem and retrying it
            // unchanged will fail again: the client has to ask for less.
            // That is a different instruction from 429 below, which means
            // the same request would be fine later.
            WagonError::TooCostly(_) => 400,
            WagonError::TooManyRequests(_) => 429,
            WagonError::Timeout(_) => 504,
            WagonError::Storage(_) | WagonError::Internal(_) => 500,
        }
    }
}

impl From<std::io::Error> for WagonError {
    fn from(e: std::io::Error) -> Self {
        WagonError::Storage(e.to_string())
    }
}

impl From<serde_json::Error> for WagonError {
    fn from(e: serde_json::Error) -> Self {
        WagonError::BadRequest(format!("json: {e}"))
    }
}
