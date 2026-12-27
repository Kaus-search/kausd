//! Wagon answers in the shape an Elasticsearch client expects to read.
//!
//! Clients do not merely parse these: they index into them. A missing
//! `hits.total.value` is not a cosmetic difference, it is an exception inside
//! somebody else's library, so the shapes here are filled in completely even
//! where Wagon has nothing interesting to say.
//!
//! Wagon already writes aggregation results as `{"buckets": [...]}` with `key`
//! and `doc_count`, which is Elasticsearch's own shape, so those pass through
//! with only the two bookkeeping fields Elasticsearch adds to `terms`.

use serde_json::{json, Map, Value};
use wagon_core::search::SearchResponse;

/// A Wagon search response as Elasticsearch would have written it.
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
            if !h.highlight.is_empty() {
                o.insert("highlight".into(), json!(h.highlight));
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
            // Wagon counts exactly or not at all; it never estimates, so the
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

/// Add the fields Elasticsearch puts on a bucketed result and Wagon does not.
///
/// `doc_count_error_upper_bound` exists because Elasticsearch takes only the top
/// terms of each shard and may miss some. Wagon merges all of them, so it is
/// genuinely zero. `sum_other_doc_count` is there already where `size` cut any
/// buckets off.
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
            out.entry("sum_other_doc_count").or_insert(json!(0));
        }
    }
    match out.get_mut("buckets") {
        Some(Value::Array(buckets)) => buckets.iter_mut().for_each(|b| *b = agg(b)),
        Some(Value::Object(buckets)) => buckets.values_mut().for_each(|b| *b = agg(b)),
        _ => {}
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

/// Give each `min`, `max`, `avg` and `sum` in a response the `value` that a
/// client reads it from, and each date or boolean bucket its `key_as_string`.
///
/// The engine answers all four with one `stats`, and only the request says
/// which number was asked for. The rest of the `stats` stays, for callers who
/// read those before `value` was here.
pub fn metric_values(out: &mut Value, request: &Value) {
    if let Some(answers) = out.get_mut("aggregations") {
        metric_values_in(answers, request);
    }
}

fn metric_values_in(answers: &mut Value, request: &Value) {
    let Some(specs) = request
        .get("aggs")
        .or_else(|| request.get("aggregations"))
        .and_then(Value::as_object)
    else {
        return;
    };
    for (name, spec) in specs {
        let Some(answer) = answers.get_mut(name) else {
            continue;
        };
        for metric in ["min", "max", "avg", "sum"] {
            if spec.get(metric).is_some() {
                answer["value"] = answer[metric].clone();
            }
        }
        if let Some(buckets) = answer.get_mut("buckets").and_then(Value::as_array_mut) {
            let zone = spec
                .get("date_histogram")
                .map(|h| h.get("time_zone").and_then(Value::as_str));
            for bucket in buckets {
                let written = match (&bucket["key"], zone) {
                    (Value::Bool(b), _) => {
                        let written = b.to_string();
                        bucket["key"] = json!(u8::from(*b));
                        written
                    }
                    (Value::Number(ms), Some(zone)) => {
                        // The request was answered, so its zone was read once.
                        let offset = zone.map_or(Ok(0), crate::search::fixed_offset);
                        wagon_core::date::format_iso(ms.as_i64().unwrap_or(0), offset.unwrap_or(0))
                    }
                    _ => continue,
                };
                bucket["key_as_string"] = json!(written);
            }
        }
        match answer.get_mut("buckets") {
            Some(Value::Array(buckets)) => {
                buckets.iter_mut().for_each(|b| metric_values_in(b, spec));
            }
            Some(Value::Object(buckets)) => {
                buckets.values_mut().for_each(|b| metric_values_in(b, spec));
            }
            _ => metric_values_in(answer, spec),
        }
    }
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
        "name": "wagon",
        "cluster_name": cluster_name,
        "cluster_uuid": "wagon-single-node",
        "version": {
            // Wagon is not Elasticsearch or OpenSearch and does not claim to be:
            // `distribution` says `wagon`, plainly, to anything that looks.
            //
            // The number is the API generation Wagon answers for, and 7.10.2 is
            // the accurate one -- it is the surface implemented here, down to
            // `hits.total` being an object rather than a bare number. It also
            // happens to be what strict clients require: opensearch-ruby accepts
            // any distribution on a 7.x version and refuses anything newer that
            // is not OpenSearch itself, because a later number would promise
            // features (runtime fields, the point-in-time API, kNN) that are not
            // here. Claiming 8.x would be both a lie and a worse experience: the
            // client would send requests Wagon must refuse.
            "distribution": "wagon",
            "number": "7.10.2",
            "build_flavor": "default",
            "build_type": "docker",
            "build_hash": "unknown",
            "build_date": "unknown",
            "build_snapshot": false,
            "lucene_version": "8.7.0",
            "minimum_wire_compatibility_version": "6.8.0",
            "minimum_index_compatibility_version": "6.0.0-beta1",
            "wagon_version": version
        },
        "tagline": "You Know, for Search"
    })
}

/// `GET /_cluster/health`.
/// One shard's copies, and whether the node holding each could be reached.
pub struct ShardHealth {
    /// Reachable copies, the leader counted first if it is one of them.
    pub available: usize,
    /// Copies whose node did not answer.
    pub missing: usize,
    /// Whether the node leading this shard answered. A shard whose leader is
    /// gone can still be read and cannot be written.
    pub leader_available: bool,
}

/// Cluster health as an operator reads it: the colour is about what one more
/// failure would cost.
///
/// * **red** -- a shard has no reachable copy. Searches over this index are
///   incomplete or refused right now.
/// * **yellow** -- every shard can be read, but at least one has fewer
///   copies than it was given. Either a node is down or a shard was never
///   replicated; both mean one more failure loses data.
/// * **green** -- every copy of every shard answered.
///
/// This used to be the constant `green`, with the index count standing in
/// for the shard count. On one node holding everything that was true by
/// definition. With shards on several nodes and copies of each it became a
/// lie told to exactly the person who most needs the truth, since this is
/// the endpoint an operator pages on.
pub fn cluster_health(cluster_name: &str, nodes: usize, shards: &[ShardHealth]) -> Value {
    let active: usize = shards.iter().map(|s| s.available).sum();
    let unassigned: usize = shards.iter().map(|s| s.missing).sum();
    let primaries = shards.iter().filter(|s| s.leader_available).count();
    let unreadable = shards.iter().any(|s| s.available == 0);
    let status = if unreadable {
        "red"
    } else if unassigned > 0 {
        "yellow"
    } else {
        "green"
    };
    let total = active + unassigned;
    let percent = if total == 0 {
        100.0
    } else {
        (active as f64 / total as f64) * 100.0
    };
    json!({
        "cluster_name": cluster_name,
        "status": status,
        "timed_out": false,
        "number_of_nodes": nodes,
        "number_of_data_nodes": nodes,
        "active_primary_shards": primaries,
        "active_shards": active,
        "relocating_shards": 0,
        "initializing_shards": 0,
        "unassigned_shards": unassigned,
        "delayed_unassigned_shards": 0,
        "number_of_pending_tasks": 0,
        "number_of_in_flight_fetch": 0,
        "task_max_waiting_in_queue_millis": 0,
        "active_shards_percent_as_number": percent
    })
}

#[cfg(test)]
mod health_tests {
    use super::*;

    fn shard(available: usize, missing: usize, leader: bool) -> ShardHealth {
        ShardHealth {
            available,
            missing,
            leader_available: leader,
        }
    }

    #[test]
    fn every_copy_answering_is_green() {
        let h = cluster_health("wagon", 2, &[shard(2, 0, true), shard(2, 0, true)]);
        assert_eq!(h["status"], "green");
        assert_eq!(h["active_shards"], 4);
        assert_eq!(h["unassigned_shards"], 0);
        assert_eq!(h["active_shards_percent_as_number"], 100.0);
    }

    #[test]
    fn a_shard_down_to_its_last_copy_is_yellow() {
        // Readable, and one failure from not being. This is the case the
        // old constant `green` hid, and the one an operator most needs to
        // see: nothing is broken yet and something must be done anyway.
        let h = cluster_health("wagon", 1, &[shard(1, 1, true), shard(2, 0, true)]);
        assert_eq!(h["status"], "yellow");
        assert_eq!(h["active_shards"], 3);
        assert_eq!(h["unassigned_shards"], 1);
    }

    #[test]
    fn an_unreplicated_index_on_a_live_node_is_green() {
        // One copy that answers is not yellow. Yellow means fewer copies
        // than were asked for; an index given one copy has all of them.
        let h = cluster_health("wagon", 1, &[shard(1, 0, true), shard(1, 0, true)]);
        assert_eq!(h["status"], "green");
    }

    #[test]
    fn a_shard_with_no_copy_left_is_red() {
        let h = cluster_health("wagon", 1, &[shard(0, 2, false), shard(2, 0, true)]);
        assert_eq!(h["status"], "red");
        assert_eq!(h["active_shards"], 2);
        assert_eq!(h["unassigned_shards"], 2);
        assert_eq!(h["active_shards_percent_as_number"], 50.0);
    }

    #[test]
    fn a_shard_that_can_be_read_and_not_written_is_counted_as_both() {
        // The node leading it is gone, so a replica answers searches and
        // nothing may write. `active_primary_shards` is how that shows:
        // the shard is active, its primary is not.
        let h = cluster_health("wagon", 1, &[shard(1, 1, false)]);
        assert_eq!(h["status"], "yellow");
        assert_eq!(h["active_shards"], 1);
        assert_eq!(h["active_primary_shards"], 0);
    }

    #[test]
    fn an_empty_cluster_is_green_rather_than_undefined() {
        let h = cluster_health("wagon", 1, &[]);
        assert_eq!(h["status"], "green");
        assert_eq!(h["active_shards_percent_as_number"], 100.0);
    }
}
