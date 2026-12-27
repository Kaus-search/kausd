//! Fill `_source` into the documents a `top_hits` aggregation returned.
//!
//! The aggregation collectors run where only columns are in scope: they can
//! say which documents won a bucket and what they scored, and they cannot
//! read a body. So both engines render `top_hits` as `_id` and `_score`, and
//! the bodies are filled here, afterwards, from the document store.
//!
//! Shared by the Tantivy engine and the in-memory one on purpose. The two
//! exist to be compared, and `_source` is exactly the kind of detail where a
//! second implementation agrees until the day it does not.
//!
//! The walk is the risky part, and it is why this is one function rather than
//! a line in each engine. The bounded document store shipped having covered
//! `doc_get` and not `doc_mget`, `fill_source` or the highlighter, and search
//! returned bodiless hits until a live server showed it. A `top_hits` nested
//! inside a `filters` inside a `terms` is another such path, so this descends
//! the whole tree rather than the shapes anyone thought of.

use serde_json::Value;
use wagon_core::{DocId, Result};

/// Every `_id` in every `hits.hits` array anywhere in `aggs`, in walk order.
///
/// Only inside a `hits` object's `hits` array: an `_id` elsewhere in an
/// aggregation body is somebody's field name, not a document reference.
fn collect_ids(node: &Value, out: &mut Vec<DocId>) {
    match node {
        Value::Object(map) => {
            if let Some(hits) = map.get("hits").and_then(|h| h.get("hits")) {
                if let Some(arr) = hits.as_array() {
                    for hit in arr {
                        if let Some(id) = hit.get("_id").and_then(Value::as_str) {
                            out.push(DocId::from(id.to_string()));
                        }
                    }
                }
            }
            for v in map.values() {
                collect_ids(v, out);
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_ids(v, out);
            }
        }
        _ => {}
    }
}

/// Insert each hit's `_source`, taking bodies from `bodies` in the same walk
/// order `collect_ids` produced.
fn insert_sources(node: &mut Value, bodies: &mut std::vec::IntoIter<Option<Value>>) {
    match node {
        Value::Object(map) => {
            if let Some(arr) = map
                .get_mut("hits")
                .and_then(|h| h.get_mut("hits"))
                .and_then(Value::as_array_mut)
            {
                for hit in arr.iter_mut() {
                    if hit.get("_id").and_then(Value::as_str).is_none() {
                        continue;
                    }
                    // `None` is a document the store could not produce --
                    // evicted from a capped store, or deleted between the
                    // search and this read. Leaving `_source` out says that;
                    // inventing an empty object would not.
                    if let Some(Some(body)) = bodies.next() {
                        if let Some(obj) = hit.as_object_mut() {
                            obj.insert("_source".to_string(), body);
                        }
                    }
                }
            }
            for v in map.values_mut() {
                insert_sources(v, bodies);
            }
        }
        Value::Array(items) => {
            for v in items {
                insert_sources(v, bodies);
            }
        }
        _ => {}
    }
}

/// An engine's bulk document read: answers in the order asked, with `None`
/// for a document it cannot produce.
pub(crate) type BulkRead<'a> = dyn Fn(&[DocId]) -> Result<Vec<Option<Value>>> + 'a;

/// Fill `_source` into every `top_hits` document under `aggs`.
///
/// `fetch` is the engine's bulk read, answering in the order asked and
/// `None` for a document it cannot produce. One call for the whole tree: a
/// `top_hits` under a thousand-bucket `terms` is one read, not a thousand,
/// which is the N+1 the aggregation exists to avoid.
pub(crate) fn fill_top_hits_source(
    aggs: &mut std::collections::BTreeMap<String, Value>,
    fetch: &BulkRead<'_>,
) -> Result<()> {
    let mut ids = Vec::new();
    for v in aggs.values() {
        collect_ids(v, &mut ids);
    }
    if ids.is_empty() {
        return Ok(());
    }
    let bodies = fetch(&ids)?;
    debug_assert_eq!(
        bodies.len(),
        ids.len(),
        "the bulk read answered a different number of documents than it was asked for"
    );
    let mut bodies = bodies.into_iter();
    for v in aggs.values_mut() {
        insert_sources(v, &mut bodies);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(id: &str) -> Value {
        json!({"id": id, "title": format!("doc {id}")})
    }

    /// The nesting #46 asked for: `top_hits` under `filters` under `terms`.
    #[test]
    fn a_top_hits_two_levels_down_still_gets_its_bodies() {
        let mut aggs = std::collections::BTreeMap::new();
        aggs.insert(
            "by_topic".to_string(),
            json!({"buckets": [{
                "key": "tech", "doc_count": 2,
                "recent": {"buckets": {"fresh": {"doc_count": 1,
                    "best": {"hits": {"total": {"value": 1}, "hits": [
                        {"_id": "a", "_score": 1.0}]}}}}}
            }]}),
        );
        let asked = std::cell::RefCell::new(Vec::new());
        fill_top_hits_source(&mut aggs, &|ids| {
            asked.borrow_mut().extend(ids.iter().map(|i| i.to_string()));
            Ok(ids.iter().map(|i| Some(body(&i.to_string()))).collect())
        })
        .unwrap();
        assert_eq!(asked.borrow().as_slice(), ["a"]);
        let got = &aggs["by_topic"]["buckets"][0]["recent"]["buckets"]["fresh"]["best"]["hits"]
            ["hits"][0]["_source"];
        assert_eq!(got, &body("a"), "a nested top_hits came back bodiless");
    }

    /// One read for the whole tree, not one per bucket.
    #[test]
    fn every_bucket_is_fetched_in_a_single_call() {
        let mut aggs = std::collections::BTreeMap::new();
        aggs.insert(
            "t".to_string(),
            json!({"buckets": [
                {"key": "a", "top": {"hits": {"hits": [{"_id": "1", "_score": 2.0},
                                                       {"_id": "2", "_score": 1.0}]}}},
                {"key": "b", "top": {"hits": {"hits": [{"_id": "3", "_score": 3.0}]}}}
            ]}),
        );
        let calls = std::cell::Cell::new(0);
        fill_top_hits_source(&mut aggs, &|ids| {
            calls.set(calls.get() + 1);
            Ok(ids.iter().map(|i| Some(body(&i.to_string()))).collect())
        })
        .unwrap();
        assert_eq!(calls.get(), 1, "one read for the tree");
        assert_eq!(
            aggs["t"]["buckets"][1]["top"]["hits"]["hits"][0]["_source"],
            body("3")
        );
    }

    /// A capped store that evicted a body leaves `_source` out rather than
    /// inventing one, and does not shift the bodies of its neighbours.
    #[test]
    fn an_evicted_document_leaves_source_out_and_does_not_shift_the_rest() {
        let mut aggs = std::collections::BTreeMap::new();
        aggs.insert(
            "t".to_string(),
            json!({"hits": {"hits": [
                {"_id": "1", "_score": 3.0},
                {"_id": "2", "_score": 2.0},
                {"_id": "3", "_score": 1.0}]}}),
        );
        fill_top_hits_source(&mut aggs, &|ids| {
            Ok(ids
                .iter()
                .map(|i| {
                    let s = i.to_string();
                    if s == "2" {
                        None
                    } else {
                        Some(body(&s))
                    }
                })
                .collect())
        })
        .unwrap();
        let hits = aggs["t"]["hits"]["hits"].as_array().unwrap().clone();
        assert_eq!(hits[0]["_source"], body("1"));
        assert!(
            hits[1].get("_source").is_none(),
            "an evicted body was invented"
        );
        assert_eq!(
            hits[2]["_source"],
            body("3"),
            "the evicted one shifted its neighbour"
        );
    }

    /// An `_id` that is somebody's bucket key is not a document reference.
    #[test]
    fn an_id_outside_a_hits_array_is_left_alone() {
        let mut aggs = std::collections::BTreeMap::new();
        aggs.insert(
            "t".to_string(),
            json!({"buckets": [{"key": "_id", "doc_count": 4}]}),
        );
        let called = std::cell::Cell::new(false);
        fill_top_hits_source(&mut aggs, &|_| {
            called.set(true);
            Ok(vec![])
        })
        .unwrap();
        assert!(!called.get(), "walked into something that was not a hit");
    }
}
