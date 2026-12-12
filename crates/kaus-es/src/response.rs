//! Kaus answers in the shape an Elasticsearch client expects to read.
//!
//! Clients do not merely parse these: they index into them. A missing
//! `hits.total.value` is not a cosmetic difference, it is an exception inside
//! somebody else's library, so the shapes here are filled in completely even
//! where Kaus has nothing interesting to say.
//!
//! Kaus already writes aggregation results as `{"buckets": [...]}` with `key`
//! and `doc_count`, which is Elasticsearch's own shape, so those pass through
//! with only the two bookkeeping fields Elasticsearch adds to `terms`.

use kaus_core::search::SearchResponse;
use serde_json::{json, Map, Value};

/// A Kaus search response as Elasticsearch would have written it.
pub fn search(index: &str, resp: &SearchResponse) -> Value {
    let hits: Vec<Value> = resp
        .hits
        .iter()
        .map(|h| {
            let mut o = Map::new();
            o.insert("_index".into(), json!(index));
            o.insert("_id".into(), json!(h.id));
            o.insert("_score".into(), json!(h.score));
            if let Some(src) = &h.source {
                o.insert(
                    "_source".into(),
                    Value::Object(
                        src.iter()
                            .map(|(k, v)| {
                                (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null))
                            })
                            .collect(),
                    ),
                );
            }
            if !h.sort_values.is_empty() {
                o.insert("sort".into(), json!(h.sort_values));
            }
            Value::Object(o)
        })
        .collect();

    let max_score = resp
        .hits
        .iter()
        .map(|h| h.score)
        .fold(None::<f32>, |acc, s| Some(acc.map_or(s, |a: f32| a.max(s))));

    let mut out = json!({
        "took": resp.took_ms,
        "timed_out": resp.timed_out,
        "_shards": {"total": 1, "successful": 1, "skipped": 0, "failed": 0},
        "hits": {
            // Kaus counts exactly or not at all; it never estimates, so the
            // relation is always `eq` and never a guess dressed up as one.
            "total": {"value": resp.total, "relation": "eq"},
            "max_score": max_score.map(|s| json!(s)).unwrap_or(Value::Null),
            "hits": hits
        }
    });

    if !resp.aggs.is_empty() {
        let mut aggs = Map::new();
        for (name, result) in &resp.aggs {
            aggs.insert(name.clone(), agg(result));
        }
        out["aggregations"] = Value::Object(aggs);
    }
    out
}

/// Add the fields Elasticsearch puts on a bucketed result and Kaus does not.
///
/// `doc_count_error_upper_bound` and `sum_other_doc_count` exist because
/// Elasticsearch gathers terms from many shards and may miss some. Kaus is one
/// machine and counts every document it holds, so both are genuinely zero --
/// this is not a stub, it is the true value.
fn agg(result: &Value) -> Value {
    let Some(obj) = result.as_object() else {
        return result.clone();
    };
    let mut out = obj.clone();
    if obj.contains_key("buckets") && !obj.contains_key("doc_count_error_upper_bound") {
        // Only `terms` carries these; a range bucket list does not.
        let keyed_by_range = obj
            .get("buckets")
            .and_then(Value::as_array)
            .map(|b| {
                b.iter()
                    .any(|x| x.get("from").is_some() || x.get("to").is_some())
            })
            .unwrap_or(false);
        if !keyed_by_range {
            out.insert("doc_count_error_upper_bound".into(), json!(0));
            out.insert("sum_other_doc_count".into(), json!(0));
        }
    }
    // Sub-aggregations under a `filter` are themselves bucket lists.
    let keys: Vec<String> = out.keys().cloned().collect();
    for k in keys {
        if k == "buckets" || k == "doc_count" {
            continue;
        }
        if out[&k].is_object() {
            let fixed = agg(&out[&k]);
            out.insert(k, fixed);
        }
    }
    Value::Object(out)
}

/// The error envelope Elasticsearch clients read when something goes wrong.
///
/// Searchkick and the Ruby client both reach into `error.type` and
/// `error.reason` to decide what a failure was, so a bare string here would be
/// read as an unexpected failure rather than the clear message it is.
pub fn error(status: u16, kind: &str, reason: &str) -> Value {
    json!({
        "error": {
            "root_cause": [{"type": kind, "reason": reason}],
            "type": kind,
            "reason": reason
        },
        "status": status
    })
}

/// The banner `GET /` returns, which clients read to decide what they are
/// talking to and therefore which features to use.
pub fn root(cluster_name: &str, version: &str) -> Value {
    json!({
        "name": "kaus",
        "cluster_name": cluster_name,
        "cluster_uuid": "kaus-single-node",
        "version": {
            // Kaus is not Elasticsearch or OpenSearch and does not claim to be:
            // `distribution` says `kaus`, plainly, to anything that looks.
            //
            // The number is the API generation Kaus answers for, and 7.10.2 is
            // the accurate one -- it is the surface implemented here, down to
            // `hits.total` being an object rather than a bare number. It also
            // happens to be what strict clients require: opensearch-ruby accepts
            // any distribution on a 7.x version and refuses anything newer that
            // is not OpenSearch itself, because a later number would promise
            // features (runtime fields, the point-in-time API, kNN) that are not
            // here. Claiming 8.x would be both a lie and a worse experience: the
            // client would send requests Kaus must refuse.
            "distribution": "kaus",
            "number": "7.10.2",
            "build_flavor": "default",
            "build_type": "docker",
            "build_hash": "unknown",
            "build_date": "unknown",
            "build_snapshot": false,
            "lucene_version": "8.7.0",
            "minimum_wire_compatibility_version": "6.8.0",
            "minimum_index_compatibility_version": "6.0.0-beta1",
            "kaus_version": version
        },
        "tagline": "You Know, for Search"
    })
}

/// `GET /_cluster/health`.
pub fn cluster_health(cluster_name: &str, indices: usize) -> Value {
    json!({
        "cluster_name": cluster_name,
        // One node that holds every shard is green by definition: there is no
        // unassigned replica to be yellow about.
        "status": "green",
        "timed_out": false,
        "number_of_nodes": 1,
        "number_of_data_nodes": 1,
        "active_primary_shards": indices,
        "active_shards": indices,
        "relocating_shards": 0,
        "initializing_shards": 0,
        "unassigned_shards": 0,
        "delayed_unassigned_shards": 0,
        "number_of_pending_tasks": 0,
        "number_of_in_flight_fetch": 0,
        "task_max_waiting_in_queue_millis": 0,
        "active_shards_percent_as_number": 100.0
    })
}
