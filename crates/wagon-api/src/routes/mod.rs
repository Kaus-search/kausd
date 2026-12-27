//! The router: every route in SPEC.md, plus the operational endpoints.

mod cat;
mod cluster;
mod es;

pub use es::envelope as es_envelope;
/// Rollover conditions, kept apart from the route that evaluates them.
pub mod es_rollover;
/// Index templates, which say what an index should be before one exists.
pub mod es_templates;
mod indices;
mod internal;
mod queries;
pub(crate) mod read;
/// Requests about one document, sent to the node that holds it.
mod relay;
/// Changing a placement by moving the data, rather than only recording it.
mod relocation;
mod repositories;
mod write;

pub use relocation::freeze_layer;
pub(crate) use relocation::go_by;

use crate::engine::Engine;
use crate::error::{ApiError, ApiResult};
use crate::named::NamedQueries;
use crate::obs;
use axum::extract::DefaultBodyLimit;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{middleware, Json, Router};
use metrics_exporter_prometheus::PrometheusHandle;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tower_http::trace::TraceLayer;
use wagon_core::{Result, WagonError};

/// The largest request body that is read. OpenSearch's default, because bulk
/// loaders are tuned to it.
///
/// The framework's own is 2 MB, which a bulk request of a few hundred ordinary
/// documents is over.
pub const MAX_BODY_BYTES: usize = 100 * 1024 * 1024;

/// Everything a handler needs. Cheap to clone: three `Arc`s and two numbers.
#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<dyn Engine>,
    /// For sending a request on to the node that holds its shard.
    pub peers: Arc<crate::forward::Peers>,
    /// Who may do what. `Authenticator::open()` by default, which
    /// authenticates nobody and permits everything.
    pub auth: Arc<wagon_auth::Authenticator>,
    /// How fast one caller may ask. Off by default.
    pub limiter: Arc<crate::ratelimit::RateLimiter>,
    pub queries: Arc<NamedQueries>,
    /// Index aliases, which only the Elasticsearch-compatible routes use.
    pub aliases: Arc<crate::es_aliases::Aliases>,
    /// Index templates: what an index matching a pattern should be, for the
    /// time-series indices that are born on a schedule rather than by hand.
    pub templates: Arc<es_templates::Templates>,
    /// Shard moves this node is part of, and the writes they are holding
    /// off. See [`crate::relocate`].
    pub relocations: Arc<crate::relocate::Relocations>,
    /// What this node knows about the nodes holding other copies.
    pub replicas: Arc<crate::replicate::Replicas>,
    pub metrics: Option<PrometheusHandle>,
    /// What one request is allowed to cost. See `wagon_core::limits`.
    pub limits: Arc<wagon_core::limits::Limits>,
    /// Applied when a `SearchRequest` does not set `timeout_ms`.
    pub default_timeout_ms: u64,
    /// How long `?refresh=wait_for` waits before giving up with 504.
    pub wait_for_timeout_ms: u64,
}

impl AppState {
    pub fn new(engine: Arc<dyn Engine>) -> Self {
        let aliases = Arc::new(crate::es_aliases::Aliases::load(engine.data_dir()));
        let templates = Arc::new(es_templates::Templates::load(engine.data_dir()));
        let node_id = engine.node_id();
        AppState {
            engine,
            peers: Arc::new(crate::forward::Peers::new(
                node_id,
                std::time::Duration::from_secs(30),
            )),
            auth: wagon_auth::Authenticator::open(),
            limiter: crate::ratelimit::RateLimiter::off(),
            limits: Arc::new(wagon_core::limits::Limits::default()),
            queries: Arc::new(NamedQueries::new()),
            aliases,
            templates,
            relocations: crate::relocate::Relocations::new(),
            replicas: crate::replicate::Replicas::new(),
            metrics: obs::install(),
            default_timeout_ms: 5_000,
            wait_for_timeout_ms: 10_000,
        }
    }

    pub fn with_auth(mut self, auth: Arc<wagon_auth::Authenticator>) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_rate_limit(mut self, limiter: Arc<crate::ratelimit::RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    pub fn with_limits(mut self, limits: wagon_core::limits::Limits) -> Self {
        self.limits = Arc::new(limits);
        self
    }

    pub fn with_queries(mut self, queries: Arc<NamedQueries>) -> Self {
        self.queries = queries;
        self
    }

    pub fn with_default_timeout_ms(mut self, ms: u64) -> Self {
        self.default_timeout_ms = ms;
        self
    }
}

/// Build the router. Routes are listed in the same order as SPEC.md.
pub fn router(state: AppState) -> Router {
    Router::new()
        // What this is, for a client that has to decide what it may send.
        .route("/v1", get(version))
        // Index lifecycle.
        .route("/v1/indices", get(indices::list))
        .route(
            "/v1/indices/{index}",
            put(indices::create)
                .get(indices::get)
                .delete(indices::delete),
        )
        // Writes.
        .route("/v1/indices/{index}/_doc", post(write::index_doc))
        .route("/v1/indices/{index}/_update", post(write::update))
        .route("/v1/indices/{index}/_counters", post(write::counters))
        .route(
            "/v1/indices/{index}/_counters/{id}",
            get(read::get_counters),
        )
        .route(
            "/v1/indices/{index}/_doc/{id}",
            get(read::get_doc).delete(write::delete_doc),
        )
        .route("/v1/indices/{index}/_bulk", post(write::bulk))
        .route("/v1/indices/{index}/_refresh", post(write::refresh))
        // Reads.
        .route("/v1/indices/{index}/_search", post(read::search))
        .route("/v1/indices/{index}/_count", post(read::count))
        // One node asking another, during a search that spans nodes. The
        // index is in the path so the ordinary authorization check applies.
        .route("/_internal/{index}/_term_stats", post(internal::term_stats))
        .route("/_internal/{index}/_suggest", post(internal::suggest))
        .route(
            "/_internal/{index}/_shard_search",
            post(internal::shard_search),
        )
        // A primary handing its writes to the nodes holding the other
        // copies. Writing to an index is the permission it checks, because
        // taking these events is writing to it.
        .route(
            "/_internal/{index}/_replicate",
            post(crate::replicate::receive).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/_internal/{index}/_fields",
            post(crate::replicate::receive_fields),
        )
        // The whole of a shard, for a copy its leader's log cannot bring up
        // to date.
        .route(
            "/_internal/{index}/_copy/{shard}/{token}",
            post(crate::replicate::receive_piece).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/_internal/{index}/_copy/{shard}/{token}/_install",
            post(crate::replicate::install).layer(DefaultBodyLimit::disable()),
        )
        .route("/v1/indices/{index}/_analyze", post(read::analyze))
        .route("/v1/indices/{index}/_suggest", post(read::suggest))
        .route("/v1/indices/{index}/_explain", post(read::explain))
        .route("/v1/indices/{index}/_mget", post(read::mget))
        // Named queries.
        .route("/v1/q", get(queries::list))
        .route(
            "/v1/q/{name}",
            put(queries::put_query)
                .get(queries::run)
                .delete(queries::delete),
        )
        // Operations.
        .route("/v1/_logging", get(logging_get).put(logging_put))
        .route("/v1/_cluster/role", get(role_get).put(role_put))
        .route("/v1/_cluster/promote", post(cluster::promote))
        // `PUT` records a placement this node already satisfies -- the one
        // hop a promotion makes. `POST` makes a placement true, moving a
        // shard's files to a node that does not have them, which is the
        // only way a cluster can be grown or drained. Same path because it
        // is the same thing at two depths, and because one path is one
        // entry in the privilege table rather than five.
        .route(
            "/v1/indices/{index}/_schema",
            put(cluster::put_schema).post(relocation::change_placement),
        )
        .route("/v1/_snapshot", post(snapshot).get(repositories::list))
        .route(
            "/v1/_snapshot/{repo}",
            put(repositories::put)
                .get(repositories::get)
                .delete(repositories::delete),
        )
        .route(
            "/v1/_snapshot/{repo}/{name}/_restore",
            post(repositories::restore),
        )
        .route(
            "/v1/_snapshot/{repo}/{name}",
            put(repositories::backup)
                .get(repositories::list_backups)
                .delete(repositories::delete_backup),
        )
        // The Elasticsearch-compatible surface. Fixed paths first: `/{index}`
        // would otherwise swallow `/_cluster/health` and its kin.
        // The `_cat` endpoints, which are the ones an operator types
        // first. Fixed paths, so they go beside the other fixed ones.
        .route("/_cat/health", get(cat::health))
        .route("/_cat/indices", get(cat::indices))
        .route("/_cat/shards", get(cat::shards))
        .route("/_cat/nodes", get(cat::nodes))
        .route("/_cluster/health", get(es::cluster_health))
        .route("/_cluster/health/{index}", get(es::cluster_health))
        .route("/_alias", get(es::get_aliases))
        .route("/_alias/{name}", get(es::get_alias).head(es::head_alias))
        .route("/_aliases", post(es::post_aliases))
        // Index templates and rollover: what an index should be before one
        // exists, and when to start the next one. Both fixed paths, so they
        // go with the other fixed ones, before `/{index}` can swallow them.
        .route("/_component_template", get(es::get_component_templates))
        .route(
            "/_component_template/{name}",
            put(es::put_component_template)
                .get(es::get_component_template)
                .delete(es::delete_component_template),
        )
        .route("/_index_template", get(es::get_index_templates))
        .route(
            "/_index_template/{name}",
            put(es::put_index_template)
                .get(es::get_index_template)
                .delete(es::delete_index_template),
        )
        .route("/{index}/_rollover", post(es::rollover))
        .route("/{index}/_rollover/{new_index}", post(es::rollover_to))
        .route("/_bulk", post(es::bulk))
        .route("/_search", post(es::search_all).get(es::search_all))
        .route("/_msearch", post(es::msearch).get(es::msearch))
        .route("/_mget", post(es::mget).get(es::mget))
        .route("/_reindex", post(es::reindex))
        // Scrolls. Registered before `/{index}/_search` so `_search` is not
        // read as an index name.
        .route(
            "/_search/scroll",
            post(es::scroll).get(es::scroll).delete(es::clear_scroll),
        )
        .route("/_search/scroll/{scroll_id}", delete(es::clear_scroll))
        .route(
            "/{index}",
            put(es::put_index)
                .get(es::get_index)
                .head(es::head_index)
                .delete(es::delete_index),
        )
        .route("/{index}/_alias", get(es::get_aliases))
        .route(
            "/{index}/_mapping",
            get(es::get_mapping).put(es::put_mapping),
        )
        .route(
            "/{index}/_mappings",
            get(es::get_mapping).put(es::put_mapping),
        )
        .route(
            "/{index}/_settings",
            get(es::get_settings).put(es::put_settings),
        )
        .route("/{index}/_refresh", post(es::refresh).get(es::refresh))
        .route("/{index}/_flush", post(es::refresh))
        .route("/{index}/_search", post(es::search).get(es::search))
        .route(
            "/{index}/_msearch",
            post(es::msearch_for_index).get(es::msearch_for_index),
        )
        .route(
            "/{index}/_mget",
            post(es::mget_for_index).get(es::mget_for_index),
        )
        .route("/{index}/_count", post(es::count).get(es::count))
        .route("/{index}/_bulk", post(es::bulk_for_index))
        .route("/{index}/_delete_by_query", post(es::delete_by_query))
        .route(
            "/{index}/_doc/{id}",
            get(es::get_doc)
                .put(es::put_doc)
                .post(es::put_doc)
                .delete(es::delete_doc),
        )
        .route("/{index}/_doc", post(es::post_doc))
        .route("/{index}/_update/{id}", post(es::update_doc))
        .route(
            "/{index}/_create/{id}",
            put(es::create_doc).post(es::create_doc),
        )
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/openapi.yaml", get(openapi))
        .fallback(not_found)
        // Layers wrap outside-in, so the one added first runs last. The gate
        // goes on first and so sits closest to the handlers: everything it
        // refuses is still counted by `obs::track` and still traced, which is
        // how an operator sees a rise in 401s at all.
        // Innermost of all: a shard being moved refuses writes to its index,
        // and counts the ones already inside a handler so that the snapshot
        // taken for the move cannot miss a write that has been
        // acknowledged. It goes inside the replication layer because a
        // write it refuses was never applied and so has nothing to ship.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            relocation::freeze_layer,
        ))
        // Outside the handlers and inside the gate: a write is shipped to
        // the other copies before its response leaves, and only after the
        // caller has been shown to be allowed to make it.
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::replicate::layer,
        ))
        .layer(middleware::from_fn_with_state(
            crate::guard::Gate {
                auth: state.auth.clone(),
                limiter: state.limiter.clone(),
            },
            crate::guard::guard,
        ))
        // A bug in a handler is that request's 500, and not a connection that
        // closes with no answer.
        .layer(tower_http::catch_panic::CatchPanicLayer::custom(panicked))
        .layer(middleware::from_fn(obs::track))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

// ---------------------------------------------------------------- helpers ---

fn panicked(why: Box<dyn std::any::Any + Send>) -> axum::response::Response {
    let why = why
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| why.downcast_ref::<&str>().copied())
        .unwrap_or("no reason given");
    ApiError(WagonError::Internal(format!(
        "this request panicked: {why}"
    )))
    .into_response()
}

/// Run engine work off the async runtime. The engine is synchronous and may
/// block on a lock, a commit or `wait_for_offset`.
pub async fn blocking<T, F>(f: F) -> ApiResult<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r.map_err(ApiError::from),
        Err(e) => Err(ApiError(WagonError::Internal(format!("task failed: {e}")))),
    }
}

/// Create an index on every node its placement names, and then here.
///
/// Creating an index is not an event on the write log -- the schema is a file
/// each node reads at boot -- so there is nothing that carries it across on
/// its own. A schema that existed on one node alone left the others rejecting
/// the writes replicated to them and unable to answer a scattered search, and
/// nothing said so until a write failed.
///
/// The peers are told before the local create rather than after: a node that
/// refuses the schema should leave the cluster as it was, and the node the
/// operator is talking to is the one it can most easily undo by hand.
///
/// Every route that creates an index comes through here -- the native one, the
/// Elasticsearch-compatible `PUT /{index}`, an index born from a template, and
/// the one a rollover starts. They each had their own call to the engine once,
/// and only one of them propagated, which is precisely the kind of difference
/// nobody notices until a write to a shard on another node is refused.
pub(crate) async fn create_index_everywhere(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    schema: wagon_core::IndexSchema,
) -> ApiResult<crate::engine::Created> {
    let index = schema.name.clone();

    // Every node the placement names, not just this one.
    let peers: Vec<(String, String)> =
        if crate::forward::Peers::already_forwarded(headers).is_some() {
            // A peer's copy of this request. It creates its own and stops, or
            // the three nodes of a cluster would send six requests.
            Vec::new()
        } else {
            let named = schema.nodes();
            state
                .engine
                .peer_nodes()
                .into_iter()
                .filter(|(node, _)| named.iter().any(|n| *n == node))
                .collect()
        };

    if !peers.is_empty() {
        let authorization = crate::forward::Peers::authorization(headers);
        // Sent on the native path whatever path it arrived on: one wire
        // format between nodes, which is the schema itself.
        let path = format!("/v1/indices/{index}");
        let body = serde_json::to_vec(&schema).map_err(WagonError::from)?;
        for (node, url) in peers {
            let (status, bytes) = state
                .peers
                .put(
                    &url,
                    &path,
                    body.clone().into(),
                    "application/json",
                    authorization.as_deref(),
                )
                .await
                .map_err(|e| {
                    WagonError::Internal(format!(
                        "node `{node}` holds shards of this index and could not be \
                         reached ({e}), so it would not know the schema. Nothing was \
                         created."
                    ))
                })?;
            if !status.is_success() {
                return Err(WagonError::Internal(format!(
                    "node `{node}` refused this schema ({status}: {}). Nothing was \
                     created here.",
                    String::from_utf8_lossy(&bytes)
                ))
                .into());
            }
        }
    }

    let engine = state.engine.clone();
    blocking(move || engine.create_index(schema)).await
}

/// Parse a body ourselves so malformed JSON comes back in the standard error
/// envelope instead of axum's plain-text rejection.
pub(crate) fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    if body.is_empty() {
        return serde_json::from_slice::<T>(b"{}")
            .map_err(|e| ApiError::bad_request(format!("empty body: {e}")));
    }
    serde_json::from_slice(body).map_err(|e| ApiError::bad_request(format!("json: {e}")))
}

/// `?refresh=` on a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Refresh {
    /// Return as soon as the writer has applied the event.
    #[default]
    No,
    /// Commit now, so the write is searchable before the response is sent.
    Now,
    /// Wait for the next scheduled commit to make the write searchable.
    WaitFor,
}

impl Refresh {
    fn parse(raw: Option<&str>) -> ApiResult<Refresh> {
        Ok(match raw {
            None | Some("false") => Refresh::No,
            Some("") | Some("true") => Refresh::Now,
            Some("wait_for") => Refresh::WaitFor,
            Some(other) => {
                return Err(ApiError::bad_request(format!(
                    "refresh must be true, false or wait_for, got {other:?}"
                )))
            }
        })
    }
}

/// Query string shared by every write route.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct WriteParams {
    #[serde(default)]
    pub refresh: Option<String>,
    /// Document-store precondition: `0` requires the document be absent, any
    /// other value requires the current version to match.
    #[serde(default)]
    pub if_version: Option<u64>,
}

impl WriteParams {
    pub fn refresh(&self) -> ApiResult<Refresh> {
        Refresh::parse(self.refresh.as_deref())
    }
}

/// Apply the caller's read-your-writes request after a successful write.
pub(crate) async fn settle(
    state: &AppState,
    index: &str,
    offset: u64,
    refresh: Refresh,
) -> ApiResult<()> {
    match refresh {
        Refresh::No => Ok(()),
        Refresh::Now => {
            let engine = state.engine.clone();
            let index = index.to_string();
            blocking(move || engine.refresh(&index)).await
        }
        Refresh::WaitFor => {
            let engine = state.engine.clone();
            let index = index.to_string();
            let timeout = state.wait_for_timeout_ms;
            blocking(move || engine.wait_for_offset(&index, offset, timeout)).await
        }
    }
}

/// The body every single-document write returns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteResponse {
    pub index: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub result: &'static str,
    pub offset: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
}

pub(crate) fn write_response(
    index: &str,
    id: Option<String>,
    ack: crate::engine::WriteAck,
    created_result: &'static str,
    updated_result: &'static str,
) -> Response {
    let status = if ack.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let body = WriteResponse {
        index: index.to_string(),
        id,
        result: if ack.created {
            created_result
        } else {
            updated_result
        },
        offset: ack.offset,
        version: ack.version,
    };
    (status, Json(body)).into_response()
}

// ------------------------------------------------------------ operational ---

#[derive(Debug, Serialize)]
struct Version {
    /// The server. Fixed, so a client can tell Wagon from something else
    /// answering on the same address.
    name: &'static str,
    /// Wagon's own version, from `CARGO_PKG_VERSION`.
    version: &'static str,
    /// The API generation these routes are. Bumped only by a breaking change
    /// to the `/v1` surface, so a client can feature-gate on a number that
    /// does not move for a patch release.
    api: &'static str,
}

/// `GET /v1` — what a client is talking to.
///
/// `GET /` already answers, but it answers as Elasticsearch: its
/// `version.number` is `7.10.2`, which is the API generation Wagon implements
/// and deliberately not Wagon's version, and the real one is tucked into
/// `version.wagon_version` where only someone who already knows would look.
/// That banner exists for Elasticsearch clients and must keep its shape, so
/// a native client gets a native answer here instead of being asked to parse
/// a compatibility story.
///
/// Unauthenticated, like `/healthz`. A version string is not a secret: it is
/// in the release notes, the Docker tag and the `Server` header, and a client
/// has to read it *before* it knows which authentication the server offers.
/// It names no index and says nothing about what is stored.
async fn version() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(Version {
            name: "wagon",
            version: env!("CARGO_PKG_VERSION"),
            api: "v1",
        }),
    )
}

#[derive(Debug, Serialize)]
struct Health {
    status: &'static str,
}

/// Liveness: the process is up and the router is answering. Never touches the
/// engine, so a wedged index cannot get the pod killed.
async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(Health { status: "ok" }))
}

#[derive(Debug, Serialize)]
struct Ready {
    ready: bool,
    indices: usize,
    checkpoint: crate::engine::SnapshotCoverage,
}

/// Readiness: false until the snapshot is restored and the WAL tail replayed.
/// Kubernetes keeps traffic away while this is 503.
async fn readyz(State(state): State<AppState>) -> Response {
    let ready = state.engine.ready();
    let indices = state.engine.list_indices().map(|v| v.len()).unwrap_or(0);
    let body = Ready {
        ready,
        indices,
        // The last snapshot, not the live position: reporting where the writer
        // is now under this name told an operator recovery was covered up to
        // the present whether or not a snapshot had ever been taken.
        checkpoint: state.engine.last_snapshot(),
    };
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body)).into_response()
}

async fn metrics(State(state): State<AppState>) -> Response {
    match &state.metrics {
        Some(handle) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
            handle.render(),
        )
            .into_response(),
        None => ApiError(WagonError::Internal(
            "prometheus recorder not installed in this process".into(),
        ))
        .into_response(),
    }
}

async fn openapi() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/yaml")],
        include_str!("../../openapi.yaml"),
    )
        .into_response()
}

#[derive(Debug, Serialize)]
struct SnapshotResponse {
    snapshot: String,
}

/// The log filter in force.
#[derive(Debug, Serialize)]
struct LoggingResponse {
    level: String,
}

/// A new log filter. A level, or a full `RUST_LOG`-style directive.
#[derive(Debug, Deserialize)]
struct LoggingRequest {
    level: String,
}

async fn logging_get() -> ApiResult<Json<LoggingResponse>> {
    let level = crate::log_control::current()
        .ok_or_else(|| WagonError::Internal("logging is not under runtime control".into()))?;
    Ok(Json(LoggingResponse { level }))
}

/// Change the log filter without restarting.
///
/// Restarting to raise the level costs a reopen, a log replay and a cold set
/// of readers, and tends to destroy whatever you were trying to observe. This
/// takes effect on the next event.
///
/// The change is deliberately not persisted: it lives until the process ends.
/// A level someone raised at 3am to chase one request should not quietly
/// survive into the next deploy, and the chart or the CRD remains the only
/// place a durable level is set.
async fn logging_put(Json(req): Json<LoggingRequest>) -> ApiResult<Json<LoggingResponse>> {
    use crate::log_control::LogControlError;

    crate::log_control::set(&req.level).map_err(|e| match e {
        LogControlError::Unavailable => {
            WagonError::Internal("logging is not under runtime control".into())
        }
        LogControlError::Invalid(why) => WagonError::BadRequest(why),
    })?;

    // Log the change at the one level that is always on, so the record of who
    // changed what survives the change itself -- including a change that
    // silences the very target that would have reported it.
    tracing::warn!(level = %req.level, "log filter changed at runtime");

    Ok(Json(LoggingResponse { level: req.level }))
}

#[derive(Serialize)]
struct RoleResponse {
    role: String,
    /// Log offset this node's leadership was taken at. Absent if it has never
    /// held one.
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch_by: Option<String>,
}

#[derive(Deserialize)]
struct RoleRequest {
    role: String,
}

fn role_response(l: crate::tantivy_engine::Leadership) -> RoleResponse {
    let claimed = l.epoch.is_claimed();
    RoleResponse {
        role: match l.role {
            crate::tantivy_engine::Role::Leader => "leader".to_string(),
            crate::tantivy_engine::Role::Follower => "follower".to_string(),
        },
        epoch_at: claimed.then_some(l.epoch.at),
        epoch_by: claimed.then_some(l.epoch.by),
    }
}

/// What this node is right now.
///
/// The thing an operator needs before it takes a node down: whether this is
/// the one that accepts writes.
async fn role_get(State(state): State<AppState>) -> ApiResult<Json<RoleResponse>> {
    Ok(Json(role_response(state.engine.leadership())))
}

/// Change what this node is, without restarting it.
///
/// This exists for a rollout. Restarting the leader is the last step of every
/// rolling update, and for the length of that restart nothing accepts writes.
/// Promoting a follower first shortens that to the length of this call.
///
/// Promotion is deliberately not conditional on being caught up: a node that
/// cannot reach the end of the log is exactly the node you are promoting away
/// from. Safety does not come from the new leader being ahead -- it comes from
/// the old one's writes ceasing to count the moment the new epoch lands in the
/// log, which every applier works out for itself.
///
/// Not persisted. A role someone changed by hand should not survive the next
/// restart and quietly contradict the deployment that started the process.
async fn role_put(
    State(state): State<AppState>,
    Json(req): Json<RoleRequest>,
) -> ApiResult<Json<RoleResponse>> {
    let engine = state.engine.clone();
    let wanted = req.role.to_ascii_lowercase();
    let next = blocking(move || match wanted.as_str() {
        "leader" => engine.promote(),
        "follower" => engine.demote(),
        other => Err(WagonError::BadRequest(format!(
            "role must be \"leader\" or \"follower\", got {other:?}"
        ))),
    })
    .await?;

    Ok(Json(role_response(next)))
}

async fn snapshot(State(state): State<AppState>) -> ApiResult<Json<SnapshotResponse>> {
    let engine = state.engine.clone();
    let id = blocking(move || engine.snapshot()).await?;
    Ok(Json(SnapshotResponse { snapshot: id }))
}

/// No route matched. There is no `WagonError` for this — the engine was never
/// reached — so the envelope is built directly, with the same shape.
async fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(crate::error::ErrorBody {
            error: crate::error::ErrorDetail {
                etype: "not_found".into(),
                message: "no such route".into(),
            },
        }),
    )
        .into_response()
}

/// Default search deadline for a request that does not set one.
pub(crate) fn search_deadline(state: &AppState, timeout_ms: Option<u64>) -> (u64, Duration) {
    let ms = timeout_ms.unwrap_or(state.default_timeout_ms).max(1);
    (ms, Duration::from_millis(ms))
}
