//! HTTP API, named queries and OpenAPI.
//!
//! The crate exposes one thing worth knowing about: [`router`], an axum 0.8
//! `Router` carrying every route in SPEC.md. It is built against the
//! [`Engine`] trait, never against a concrete index, so the server, the tests
//! and a future embedded host all share one HTTP surface.
//!
//! Two engines implement [`Engine`]: [`TantivyEngine`], which is the real one,
//! and [`MemEngine`], the in-memory reference implementation this crate's route
//! tests run against. `kausd --engine tantivy|mem` picks one.
//!
//! ```no_run
//! use std::sync::Arc;
//! use kaus_api::{router, AppState, MemEngine};
//!
//! let state = AppState::new(Arc::new(MemEngine::new()));
//! let app = router(state);
//! ```
//!
//! Errors always come back as `{"error": {"type": "...", "message": "..."}}`
//! with the status from `KausError::status_code()`.

pub mod engine;
pub mod error;
pub mod exprs;
pub mod mem;
pub mod named;
pub mod obs;
pub mod routes;
pub mod tantivy_engine;

pub use engine::{
    AnalyzeRequest, AnalyzeResponse, AnalyzeToken, CompiledExpr, Created, Engine, ExplainRequest,
    ExplainResponse, ExprEngine, IndexInfo, IndexStats, NullLog, StoredDoc, UnavailableExprEngine,
    WriteAck, WriteLog,
};
pub use error::{ApiError, ApiResult, ErrorBody, ErrorDetail};
pub use exprs::KausExprEngine;
pub use mem::MemEngine;
pub use named::{NamedQueries, NamedQuery};
pub use routes::{router, AppState};
pub use tantivy_engine::{EngineOptions, Recovered, TantivyEngine};

/// The OpenAPI 3 document, also served at `GET /openapi.yaml`.
pub const OPENAPI_YAML: &str = include_str!("../openapi.yaml");
