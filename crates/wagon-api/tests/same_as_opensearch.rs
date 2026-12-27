//! Searches Wagon once answered differently from OpenSearch, with the answers
//! OpenSearch 2.17.1 gives. `scripts/compare-opensearch.py` found them, and
//! looks for more.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, EngineOptions, TantivyEngine};

async fn call(app: &axum::Router, method: &str, uri: &str, body: &Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// Four documents, the last of which has almost nothing.
async fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let opts = EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    };
    let engine = Arc::new(TantivyEngine::open(opts).expect("open"));
    let app = router(AppState::new(engine));
    let mappings = json!({"mappings": {"properties": {
        "t": {"type": "text"}, "tag": {"type": "keyword"}, "n": {"type": "long"},
        "f": {"type": "double"}, "b": {"type": "boolean"}, "at": {"type": "date"},
        "o": {"properties": {"x": {"type": "keyword"}, "yy": {"type": "long"}}}}}});
    let (status, body) = call(&app, "PUT", "/t", &mappings).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let docs = [
        json!({"t": "red fox", "tag": "a", "n": 1, "f": -0.5, "b": true, "at": "2024-01-01",
               "o.x": "p", "o.yy": 1}),
        json!({"t": "red", "tag": "a", "n": 2, "f": 0.5, "b": false, "at": "2024-03-15"}),
        json!({"t": "blue fox", "tag": "b", "n": -3, "f": 7.25, "b": true, "at": "2025-01-01"}),
        json!({"t": "green", "tag": "c"}),
    ];
    for (i, doc) in docs.iter().enumerate() {
        let (status, body) = call(&app, "PUT", &format!("/t/_doc/{i}"), doc).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = call(&app, "POST", "/t/_refresh", &json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (app, dir)
}

/// The ids and scores found, best first.
async fn found(app: &axum::Router, search: &Value) -> (Value, Vec<(String, Value)>) {
    let (status, body) = call(app, "POST", "/t/_search", search).await;
    assert_eq!(status, StatusCode::OK, "{search}: {body}");
    let hits = body["hits"]["hits"].as_array().expect("hits");
    let hits = hits
        .iter()
        .map(|h| (h["_id"].as_str().unwrap().to_string(), h["_score"].clone()))
        .collect();
    (body["hits"]["max_score"].clone(), hits)
}

async fn all_score(app: &axum::Router, query: Value, ids: &[&str], score: f64) {
    let (_, mut hits) = found(app, &json!({"query": query})).await;
    hits.sort_by(|a, b| a.0.cmp(&b.0));
    let expected: Vec<_> = ids.iter().map(|i| (i.to_string(), json!(score))).collect();
    assert_eq!(hits, expected, "{query}");
}

#[tokio::test]
async fn a_fraction_is_not_cut_down_to_a_whole_number() {
    let (app, _dir) = app().await;
    for (query, ids) in [
        (json!({"range": {"n": {"gt": 1.5}}}), vec!["1"]),
        (json!({"range": {"n": {"gte": 1.5}}}), vec!["1"]),
        (json!({"range": {"n": {"lt": 1.5}}}), vec!["0", "2"]),
        (
            json!({"range": {"n": {"gte": -2.5, "lte": 1.5}}}),
            vec!["0"],
        ),
        (json!({"range": {"n": {"gte": "1.5"}}}), vec!["1"]),
        (json!({"term": {"n": 1.5}}), vec![]),
        (json!({"terms": {"n": [1.5, 2]}}), vec!["1"]),
    ] {
        all_score(&app, query, &ids, 1.0).await;
    }
}

#[tokio::test]
async fn a_year_or_a_month_alone_is_its_first_day() {
    let (app, _dir) = app().await;
    for (bounds, ids) in [
        (json!({"gt": "2024"}), vec!["1", "2"]),
        (json!({"lte": "2024"}), vec!["0"]),
        (json!({"lt": "2024-03"}), vec!["0"]),
        (json!({"gt": "2024-03"}), vec!["1", "2"]),
    ] {
        all_score(&app, json!({"range": {"at": bounds}}), &ids, 1.0).await;
    }
}

#[tokio::test]
async fn a_clause_that_only_matches_is_worth_one() {
    let (app, _dir) = app().await;
    let two = json!({"term": {"n": 2}});
    let all = json!({"match_all": {}});
    let tagged = json!({"exists": {"field": "tag"}});
    let everyone = json!({"dis_max": {"queries": [all, tagged]}});
    for (query, ids, score) in [
        (two.clone(), vec!["1"], 1.0),
        (
            json!({"terms": {"tag": ["a", "b"]}}),
            vec!["0", "1", "2"],
            1.0,
        ),
        // Also where every document of a segment matches it.
        (json!({"bool": {"must": [all, two]}}), vec!["1"], 2.0),
        (
            json!({"bool": {"must": [two], "should": [everyone]}}),
            vec!["1"],
            2.0,
        ),
        (
            json!({"bool": {"must": [tagged], "filter": [{"term": {"tag": "a"}}]}}),
            vec!["0", "1"],
            1.0,
        ),
        // Nothing was matched here, only left out.
        (
            json!({"bool": {"must_not": [two]}}),
            vec!["0", "2", "3"],
            0.0,
        ),
        (
            json!({"bool": {"must_not": [two], "minimum_should_match": 1}}),
            vec!["0", "2", "3"],
            0.0,
        ),
    ] {
        all_score(&app, query, &ids, score).await;
    }
}

#[tokio::test]
async fn a_boost_counts_around_a_score_made_by_functions() {
    let (app, _dir) = app().await;
    let every = ["0", "1", "2", "3"];
    let script = json!({"script_score": {"query": {"match_all": {}},
        "script": {"source": "_score + 1"}, "boost": 2, "min_score": 3}});
    all_score(&app, script.clone(), &every, 4.0).await;
    all_score(
        &app,
        json!({"bool": {"must": [script], "boost": 2}}),
        &every,
        8.0,
    )
    .await;

    // The boost is on the score the functions start from, not on theirs.
    let weight = |mode: &str| {
        json!({"function_score": {"query": {"match_all": {}},
        "functions": [{"weight": 3}], "score_mode": "avg", "boost_mode": mode}})
    };
    for (mode, score) in [
        ("sum", 5.0),
        ("replace", 3.0),
        ("multiply", 6.0),
        ("max", 3.0),
    ] {
        let query = json!({"bool": {"must": [weight(mode)], "boost": 2}});
        all_score(&app, query, &every, score).await;
    }

    let query = json!({"boosting": {"positive": weight("replace"),
        "negative": {"term": {"n": 2}}, "negative_boost": 0.5}});
    let (max, hits) = found(&app, &json!({"query": query})).await;
    assert_eq!(max, 3.0);
    assert_eq!(hits[3], ("1".to_string(), json!(1.5)));
}

#[tokio::test]
async fn a_document_without_the_field_sorts_last() {
    let (app, _dir) = app().await;
    let first = json!({"order": "asc", "missing": "_first"});
    for (order, ids) in [
        (json!("asc"), ["2", "0", "1", "3"]),
        (json!("desc"), ["1", "0", "2", "3"]),
        (first, ["3", "2", "0", "1"]),
    ] {
        let (max, hits) = found(&app, &json!({"sort": [{"n": order}]})).await;
        // A score nobody sorted by was not worked out.
        assert_eq!(max, Value::Null, "{order}");
        let expected = ids.map(|i| (i.to_string(), Value::Null));
        assert_eq!(hits, expected, "{order}");
    }
    let (_, body) = call(&app, "GET", "/t/_search?sort=n:desc", &json!({})).await;
    assert_eq!(body["hits"]["hits"][3]["_id"], "3", "{body}");
}

#[tokio::test]
async fn source_fields_are_picked_by_pattern() {
    let (app, _dir) = app().await;
    for (asked, source) in [
        (json!(["o.*"]), json!({"o.x": "p", "o.yy": 1})),
        (json!(["o"]), json!({"o.x": "p", "o.yy": 1})),
        (json!("o.*y"), json!({"o.yy": 1})),
        (
            json!({"includes": ["*.x*", "t*"], "excludes": ["tag"]}),
            json!({"o.x": "p", "t": "red fox"}),
        ),
    ] {
        let search = json!({"query": {"term": {"n": 1}}, "_source": asked});
        let (_, body) = call(&app, "POST", "/t/_search", &search).await;
        assert_eq!(
            body["hits"]["hits"][0]["_source"], source,
            "{asked}: {body}"
        );
    }
}

#[tokio::test]
async fn buckets_are_named_and_counted_alike() {
    let (app, _dir) = app().await;
    let named = |key: Value, name: &str, count: u64| json!([key, name, count]);
    for (aggregation, buckets, others) in [
        (
            json!({"terms": {"field": "tag", "size": 1}}),
            json!([["a", null, 2]]),
            json!(2),
        ),
        (
            json!({"terms": {"field": "b"}}),
            json!([named(json!(1), "true", 2), named(json!(0), "false", 1)]),
            json!(0),
        ),
        (
            json!({"date_histogram": {"field": "at", "calendar_interval": "year"}}),
            json!([
                named(json!(1_704_067_200_000_u64), "2024-01-01T00:00:00.000Z", 2),
                named(json!(1_735_689_600_000_u64), "2025-01-01T00:00:00.000Z", 1),
            ]),
            json!(0),
        ),
        // Below zero as well, a bucket holds what is at or over its key.
        (
            json!({"histogram": {"field": "f", "interval": 1, "min_doc_count": 1}}),
            json!([[-1, null, 1], [0, null, 1], [7, null, 1]]),
            json!(0),
        ),
        (
            json!({"range": {"field": "f",
                "ranges": [{"from": 5}, {"to": 0.5}, {"from": 0.5, "to": 5}]}}),
            json!([["*-0.5", null, 1], ["0.5-5.0", null, 1], ["5.0-*", null, 1]]),
            json!(0),
        ),
    ] {
        let search = json!({"size": 0, "aggs": {"x": aggregation}});
        let (status, body) = call(&app, "POST", "/t/_search", &search).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let x = &body["aggregations"]["x"];
        let got: Vec<_> = x["buckets"].as_array().unwrap().iter().collect();
        let got: Vec<_> = got
            .iter()
            .map(|b| json!([b["key"], b["key_as_string"], b["doc_count"]]))
            .collect();
        assert_eq!(json!(got), buckets, "{search}: {body}");
        if x.get("sum_other_doc_count").is_some() {
            assert_eq!(x["sum_other_doc_count"], others, "{search}: {body}");
        }
    }
    // Answered with a width it was not asked for, until it was refused.
    let search = json!({"size": 0, "aggs": {"x": {"histogram": {"field": "f", "interval": 0.5}}}});
    let (status, _) = call(&app, "POST", "/t/_search", &search).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
