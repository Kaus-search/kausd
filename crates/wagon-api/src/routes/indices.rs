//! Index lifecycle: `PUT`, `GET` and `DELETE /v1/indices/{index}`.

use super::{blocking, parse_json, AppState};
use crate::engine::{Created, IndexInfo};
use crate::error::ApiResult;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use wagon_core::IndexSchema;

#[derive(Debug, Serialize)]
pub struct IndexList {
    pub indices: Vec<String>,
}

/// Not in SPEC.md's list, but `wagonctl index list` needs it and it costs one
/// line.
pub async fn list(State(state): State<AppState>) -> ApiResult<Json<IndexList>> {
    let engine = state.engine.clone();
    let indices = blocking(move || engine.list_indices()).await?;
    Ok(Json(IndexList { indices }))
}

#[derive(Debug, Serialize)]
pub struct Acknowledged {
    pub acknowledged: bool,
    pub index: String,
    pub created: bool,
}

/// Create an index from a schema. The body is an `IndexSchema`; `name` may be
/// omitted and is then taken from the path. Re-sending the identical schema is
/// a no-op (200); a different one is a 409.
pub async fn create(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut raw: serde_json::Value = parse_json(&body)?;
    if let Some(obj) = raw.as_object_mut() {
        match obj.get("name") {
            None => {
                obj.insert("name".into(), serde_json::Value::String(index.clone()));
            }
            Some(serde_json::Value::String(n)) if *n == index => {}
            Some(other) => {
                return Err(crate::error::ApiError::bad_request(format!(
                    "schema name {other} does not match path {index:?}"
                )))
            }
        }
    }
    // Strict at the door, lenient from the store. `IndexSchema` and the
    // types inside it are also the on-disk mapping, so they cannot carry
    // `deny_unknown_fields`: a key a newer version wrote would make an
    // existing index unopenable, which is a far worse failure than the
    // typo it would catch. The check belongs here instead, where the JSON
    // is a request and nothing has been written yet.
    reject_unknown_schema_keys(&raw)?;
    let schema: IndexSchema = serde_json::from_value(raw)
        .map_err(|e| crate::error::ApiError::bad_request(format!("schema: {e}")))?;

    // The same path the Elasticsearch-compatible create takes. One
    // implementation, because two of these drifting is exactly how the
    // schema came to reach one node through one route and every node
    // through the other.
    let created = super::create_index_everywhere(&state, &headers, schema).await?;
    let status = match created {
        Created::Yes => StatusCode::CREATED,
        Created::AlreadyIdentical => StatusCode::OK,
    };
    Ok((
        status,
        Json(Acknowledged {
            acknowledged: true,
            index,
            created: created == Created::Yes,
        }),
    )
        .into_response())
}

/// Schema and stats.
pub async fn get(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> ApiResult<Json<IndexInfo>> {
    let engine = state.engine.clone();
    let info = blocking(move || engine.index_info(&index)).await?;
    Ok(Json(info))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> ApiResult<Json<Acknowledged>> {
    let engine = state.engine.clone();
    let name = index.clone();
    blocking(move || engine.delete_index(&name)).await?;
    Ok(Json(Acknowledged {
        acknowledged: true,
        index,
        created: false,
    }))
}

/// The keys each part of a create-index body may carry.
///
/// A mapping key the server does not read is almost always a typo or a
/// borrowed Elasticsearch setting, and until this check existed it was
/// dropped in silence: `"analyser"` for `"analyzer"` left the field on the
/// standard analyzer, and nothing in the response said so.
///
/// Field types are checked by name, because the options a field accepts
/// depend on its type and offering `dims` on a keyword would be the same
/// silent shrug in a different place.
fn reject_unknown_schema_keys(raw: &serde_json::Value) -> Result<(), crate::error::ApiError> {
    const SCHEMA: &[&str] = &[
        "name",
        "id_field",
        "fields",
        "counters",
        "analyzers",
        "streaming",
        "commit_interval_ms",
        "shards",
        "routing_field",
        "shard_nodes",
    ];
    const FIELD_COMMON: &[&str] = &["name", "type", "stored", "indexed", "fast", "multi"];
    const COUNTER: &[&str] = &["name", "type", "default"];
    const ANALYZER: &[&str] = &["name", "base", "synonyms", "stopwords"];

    fn per_type(ty: &str) -> &'static [&'static str] {
        match ty {
            "text" => &["analyzer", "search_as_you_type", "positions"],
            "keyword" => &["lowercase"],
            "dense_vector" => &["dims", "similarity"],
            _ => &[],
        }
    }

    fn check(
        what: &str,
        v: &serde_json::Value,
        allowed: &[&str],
        extra: &[&str],
    ) -> Result<(), crate::error::ApiError> {
        let Some(obj) = v.as_object() else {
            return Ok(()); // Let serde report the wrong shape; it says it better.
        };
        for key in obj.keys() {
            if allowed.contains(&key.as_str()) || extra.contains(&key.as_str()) {
                continue;
            }
            let mut known: Vec<&str> = allowed.iter().chain(extra).copied().collect();
            known.sort_unstable();
            return Err(crate::error::ApiError::bad_request(format!(
                "{what}: unknown key `{key}`. Known keys: {}",
                known.join(", ")
            )));
        }
        Ok(())
    }

    check("schema", raw, SCHEMA, &[])?;

    if let Some(fields) = raw.get("fields").and_then(|f| f.as_array()) {
        for f in fields {
            let ty = f.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            check(&format!("field `{name}`"), f, FIELD_COMMON, per_type(ty))?;
        }
    }
    for (key, what, allowed) in [
        ("counters", "counter", COUNTER),
        ("analyzers", "analyzer", ANALYZER),
    ] {
        if let Some(items) = raw.get(key).and_then(|c| c.as_array()) {
            for it in items {
                let name = it.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                check(&format!("{what} `{name}`"), it, allowed, &[])?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod unknown_key_tests {
    use super::reject_unknown_schema_keys;
    use serde_json::json;

    /// The allowlist above is written out by hand, so it can drift from
    /// `FieldType`. This walks every option of every field type through it:
    /// if someone adds one to the enum and not to the list, the option
    /// starts being refused and this fails.
    #[test]
    fn every_real_field_option_survives_the_check() {
        let fields = json!([
            {"name": "a", "type": "text", "analyzer": "english",
             "search_as_you_type": true, "positions": false},
            {"name": "b", "type": "keyword", "lowercase": true},
            {"name": "c", "type": "dense_vector", "dims": 8,
             "similarity": "cosine", "fast": true},
            {"name": "d", "type": "i64", "stored": false, "indexed": true,
             "fast": true, "multi": true},
            {"name": "e", "type": "u64"},
            {"name": "f", "type": "f64"},
            {"name": "g", "type": "bool"},
            {"name": "h", "type": "date"},
            {"name": "i", "type": "json"},
        ]);
        let body = json!({
            "name": "x", "id_field": "b", "fields": fields,
            "counters": [{"name": "likes", "type": "i64", "default": 0}],
            "analyzers": [{"name": "syn", "base": "english",
                           "synonyms": [["a", "b"]], "stopwords": ["_english_"]}],
            "streaming": "h", "commit_interval_ms": 1000, "shards": 2,
            "routing_field": "b", "shard_nodes": [],
        });
        reject_unknown_schema_keys(&body).expect("a schema using everything");
    }

    #[test]
    fn a_misspelling_is_named_rather_than_dropped() {
        for (body, needle) in [
            (
                json!({"fields": [{"name": "a", "type": "text", "analyser": "english"}]}),
                "analyser",
            ),
            (
                json!({"fields": [{"name": "a", "type": "keyword", "lowercased": true}]}),
                "lowercased",
            ),
            (
                json!({"counters": [{"name": "l", "type": "i64", "initial": 0}]}),
                "initial",
            ),
            (
                json!({"analyzers": [{"name": "s", "synonym": [["a"]]}]}),
                "synonym",
            ),
            (json!({"number_of_shards": 2}), "number_of_shards"),
        ] {
            let e = reject_unknown_schema_keys(&body)
                .expect_err(&format!("accepted in silence: {body}"));
            let msg = format!("{e:?}");
            assert!(
                msg.contains(needle),
                "message does not name `{needle}`: {msg}"
            );
        }
    }

    #[test]
    fn an_option_on_the_wrong_type_is_refused() {
        // `lowercase` belongs to a keyword. On a text field the analyzer
        // has already folded the terms, so asking for it means the author
        // believed something untrue about the mapping.
        let body = json!({"fields": [{"name": "a", "type": "text", "lowercase": true}]});
        reject_unknown_schema_keys(&body).expect_err("`lowercase` on a text field");
    }
}
