//! Named queries: `PUT /v1/q/{name}` to register, `GET /v1/q/{name}?...` to run.
//!
//! The template carries the query, the ranking expression, the collapse and the
//! sort, so a client sends parameters and nothing else. Ranking changes ship
//! here, not in every caller.

use super::{blocking, parse_json, read::run_search, AppState};
use crate::error::{ApiError, ApiResult};
use crate::named::{self, NamedQuery};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use wagon_core::search::SearchResponse;
use wagon_core::Value;

#[derive(Debug, Serialize)]
pub struct QueryList {
    pub queries: Vec<NamedQuery>,
}

pub async fn list(State(state): State<AppState>) -> Json<QueryList> {
    Json(QueryList {
        queries: state.queries.list(),
    })
}

#[derive(Debug, Serialize)]
pub struct Registered {
    pub name: String,
    pub acknowledged: bool,
}

/// `PUT /v1/q/{name}` — register or replace a template. The template is checked
/// against `SearchRequest` here, so a typo fails at registration rather than on
/// the first call.
pub async fn put_query(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut q: NamedQuery = parse_json(&body)?;
    q.name = name.clone();
    let queries = state.queries.clone();
    blocking(move || queries.put(q)).await?;
    Ok((
        StatusCode::CREATED,
        Json(Registered {
            name,
            acknowledged: true,
        }),
    )
        .into_response())
}

/// `GET /v1/q/{name}?p=...` — run it.
///
/// Every query-string value is parsed into a typed [`Value`], bound into the
/// template's placeholders and also placed in `SearchRequest::params`, where
/// ranking and filter expressions can read it. `from`, `size` and `timeout_ms`
/// additionally override the template's own values.
pub async fn run(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(raw): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Json<SearchResponse>> {
    let template = state.queries.get(&name).map_err(ApiError::from)?;

    let mut params: BTreeMap<String, Value> = BTreeMap::new();
    for (k, v) in &raw {
        params.insert(k.clone(), named::parse_param(v));
    }

    let mut req = named::bind(&template, &params).map_err(ApiError::from)?;

    if let Some(v) = raw.get("from") {
        req.from = v
            .parse()
            .map_err(|_| ApiError::bad_request(format!("from must be a number, got {v:?}")))?;
    }
    if let Some(v) = raw.get("size") {
        req.size = v
            .parse()
            .map_err(|_| ApiError::bad_request(format!("size must be a number, got {v:?}")))?;
    }
    if let Some(v) = raw.get("timeout_ms") {
        req.timeout_ms = Some(v.parse().map_err(|_| {
            ApiError::bad_request(format!("timeout_ms must be a number, got {v:?}"))
        })?);
    }
    if let Some(v) = raw.get("cursor") {
        req.cursor = Some(v.clone());
    }

    run_search(&state, req, &headers).await
}

#[derive(Debug, Serialize)]
pub struct Deleted {
    pub name: String,
    pub deleted: bool,
}

pub async fn delete(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Deleted>> {
    let queries = state.queries.clone();
    let key = name.clone();
    let deleted = blocking(move || queries.delete(&key)).await?;
    Ok(Json(Deleted { name, deleted }))
}
