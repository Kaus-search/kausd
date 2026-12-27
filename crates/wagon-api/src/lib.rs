//! HTTP API, named queries and OpenAPI.
//!
//! The crate exposes one thing worth knowing about: [`router`], an axum 0.8
//! `Router` carrying every route in SPEC.md. It is built against the
//! [`Engine`] trait, never against a concrete index, so the server, the tests
//! and a future embedded host all share one HTTP surface.
//!
//! Two engines implement [`Engine`]: [`TantivyEngine`], which is the real one,
//! and [`MemEngine`], the in-memory reference implementation this crate's route
//! tests run against. `wagond --engine tantivy|mem` picks one.
//!
//! ```no_run
//! use std::sync::Arc;
//! use wagon_api::{router, AppState, MemEngine};
//!
//! let state = AppState::new(Arc::new(MemEngine::new()));
//! let app = router(state);
//! ```
//!
//! Errors always come back as `{"error": {"type": "...", "message": "..."}}`
//! with the status from `WagonError::status_code()`.

pub(crate) mod agg_source;
pub mod dashboard;
pub mod engine;
pub mod error;
pub mod es_aliases;
pub mod exprs;
pub mod forward;
pub mod guard;
pub mod log_control;
pub mod mem;
pub mod named;
pub mod object_replication;
pub mod obs;
pub mod ratelimit;
/// Moving a shard's data from one node to another, and changing the
/// placement to match.
pub mod relocate;
pub mod replicate;
pub mod routes;
/// A second transport: length-prefixed frames over one long-lived
/// connection, serving the same router as HTTP. Off unless `--socket-addr`.
pub mod socket;
pub mod tantivy_engine;

pub use dashboard::DashboardConfig;
pub use engine::{
    AnalyzeRequest, AnalyzeResponse, AnalyzeToken, CompiledExpr, Created, DocCounters, Engine,
    ExplainRequest, ExplainResponse, ExprEngine, IndexInfo, IndexStats, NullLog, StoredDoc,
    UnavailableExprEngine, WriteAck, WriteLog,
};
pub use error::{ApiError, ApiResult, ErrorBody, ErrorDetail};
pub use exprs::WagonExprEngine;
pub use mem::MemEngine;
pub use named::{NamedQueries, NamedQuery};
pub use routes::router as api_router;
pub use routes::AppState;
pub use socket::{spawn_listener as spawn_socket_listener, SocketOptions, SocketServer};
pub use tantivy_engine::{EngineOptions, Recovered, Role, TantivyEngine};

/// Every API route, plus the dashboard mounted at `/`.
///
/// The API keeps `/v1`, `/healthz`, `/readyz`, `/metrics` and `/openapi.yaml`;
/// the dashboard takes `/` and everything else, and a path under an API prefix
/// that matched no route still answers with the JSON error envelope. Use
/// [`api_router`] for the API on its own.
///
/// Whether the dashboard is served, and from where, comes from
/// [`DashboardConfig::from_process`]: `--dashboard`/`WAGON_DASHBOARD` and
/// `--dashboard-dir`/`WAGON_DASHBOARD_DIR`, declared as flags on `wagond`.
pub fn router(state: AppState) -> axum::Router {
    // The Elasticsearch error envelope is applied outside the dashboard mount,
    // because the dashboard owns the fallback: a misspelt `_search` is answered
    // there, and a client reading that answer needs it in the shape it expects
    // just as much as one that reached a real handler.
    axum::Router::new()
        .merge(dashboard::mount(
            routes::router(state),
            DashboardConfig::from_process(),
        ))
        .layer(axum::middleware::from_fn(routes::es_envelope))
}

/// The OpenAPI 3 document, also served at `GET /openapi.yaml`.
pub const OPENAPI_YAML: &str = include_str!("../openapi.yaml");
