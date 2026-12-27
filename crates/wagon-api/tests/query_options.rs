//! The settings of an OpenSearch query that decide which documents match, on
//! the in-memory reference engine, on one shard and on four.
//!
//! Every one of these used to be read and dropped: the request was answered
//! with 200 and the documents of a different query.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::{router, AppState, Engine, EngineOptions, MemEngine, TantivyEngine};

async fn call(app: &axum::Router, method: &str, uri: &str, body: String) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn engines() -> Vec<(&'static str, axum::Router, tempfile::TempDir)> {
    let mut out = Vec::new();
    for (name, shards) in [("mem", 1), ("one shard", 1), ("four shards", 4)] {
        let dir = tempfile::tempdir().unwrap();
        let engine: Arc<dyn Engine> = if name == "mem" {
            Arc::new(MemEngine::new())
        } else {
            let opts = EngineOptions {
                data_dir: dir.path().to_path_buf(),
                snapshot_interval: None,
                ..Default::default()
            };
            Arc::new(TantivyEngine::open(opts).expect("open"))
        };
        let app = router(AppState::new(engine));
        let index = json!({
            "settings": {"number_of_shards": shards},
            "mappings": {"properties": {
                "title": {"type": "text"},
                "first": {"type": "text"},
                "last": {"type": "text"},
                "tag": {"type": "keyword"},
                "n": {"type": "long"},
                "at": {"type": "date"},
            }}
        });
        let (status, body) = call(&app, "PUT", "/docs", index.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        let docs = [
            json!({"title": "quick brown fox jumps", "first": "ada", "last": "lovelace",
                   "tag": "a", "n": 1, "at": "2024-01-31T10:00:00Z"}),
            json!({"title": "brown quick", "first": "ada", "last": "turing",
                   "tag": "b", "n": 2, "at": "2024-01-31T23:30:00Z"}),
            json!({"title": "quick red panda", "first": "alan", "last": "turing",
                   "tag": ["a", "b"], "n": 3, "at": "2024-02-01T00:00:00Z"}),
            json!({"title": "slow brown bear", "first": "lovelace", "last": "smith",
                   "tag": "c", "n": 4, "at": "2023-12-31T23:59:59.999Z"}),
        ];
        let lines: String = docs
            .iter()
            .enumerate()
            .map(|(i, d)| format!("{}\n{d}\n", json!({"index": {"_id": (i + 1).to_string()}})))
            .collect();
        let (_, body) = call(&app, "POST", "/docs/_bulk?refresh=true", lines).await;
        assert_eq!(body["errors"], false, "{name}: {body}");
        out.push((name, app, dir));
    }
    out
}

async fn search(app: &axum::Router, query: &Value) -> (StatusCode, Value) {
    let body = json!({"query": query, "size": 20});
    call(app, "POST", "/docs/_search", body.to_string()).await
}

/// The ids a query matches, joined and in order.
fn ids(out: &Value) -> String {
    let mut ids: Vec<&str> = out["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["_id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    ids.concat()
}

async fn check(cases: &[(Value, &str)]) {
    for (name, app, _dir) in engines().await {
        for (query, want) in cases {
            let (status, out) = search(&app, query).await;
            assert_eq!(status, StatusCode::OK, "{name}: {query}: {out}");
            assert_eq!(ids(&out), *want, "{name}: {query}");
            assert!(out.get("wagon_notes").is_none(), "{name}: {query}: {out}");
        }
    }
}

#[tokio::test]
async fn minimum_should_match_counts_the_words() {
    let of = |text: &str, msm: Value| json!({"match": {"title": {"query": text, "minimum_should_match": msm}}});
    check(&[
        (of("quick brown fox", json!(2)), "12"),
        (of("quick brown fox", json!("100%")), "1"),
        (of("quick brown fox", json!("67%")), "12"),
        (of("quick brown fox", json!(-2)), "1234"),
        (of("quick brown fox", json!(-9)), "1234"),
        (of("quick brown fox", json!("2<-1")), "12"),
        // More than there are cannot be met, and one word is not counted.
        (of("quick brown fox", json!(4)), ""),
        (of("fox", json!(2)), "1"),
        (
            json!({"multi_match": {"query": "quick brown fox", "fields": ["title", "last"],
                                   "minimum_should_match": "67%"}}),
            "12",
        ),
        (
            json!({"match_bool_prefix": {"title": {"query": "quick brown fo",
                                                   "minimum_should_match": 3}}}),
            "1",
        ),
        (
            json!({"bool": {"should": [{"term": {"tag": "a"}}], "minimum_should_match": 2}}),
            "",
        ),
    ])
    .await;
}

#[tokio::test]
async fn a_multi_match_asks_what_its_type_says() {
    let of = |text: &str, fields: Value, more: Value| {
        let mut body = json!({"query": text, "fields": fields});
        for (k, v) in more.as_object().unwrap() {
            body[k] = v.clone();
        }
        json!({ "multi_match": body })
    };
    let names = json!(["first", "last^2"]);
    check(&[
        (
            of(
                "quick brown",
                json!(["title", "last"]),
                json!({"type": "phrase"}),
            ),
            "1",
        ),
        (
            of(
                "quick fox",
                json!(["title", "last"]),
                json!({"type": "phrase", "slop": 1}),
            ),
            "1",
        ),
        (
            of(
                "quick br",
                json!(["title", "last"]),
                json!({"type": "phrase_prefix"}),
            ),
            "1",
        ),
        (
            of(
                "brown qu",
                json!(["title"]),
                json!({"type": "bool_prefix", "operator": "and"}),
            ),
            "12",
        ),
        // Both words in one field: nobody. Across the two: one person, and not
        // the one whose first name is the other's last.
        (
            of("ada lovelace", names.clone(), json!({"operator": "and"})),
            "",
        ),
        (
            of(
                "ada lovelace",
                names.clone(),
                json!({"type": "cross_fields", "operator": "and"}),
            ),
            "1",
        ),
        (
            of(
                "ada lovelace smith",
                names,
                json!({"type": "cross_fields", "minimum_should_match": 2}),
            ),
            "14",
        ),
    ])
    .await;
}

#[tokio::test]
async fn fuzziness_leaves_the_first_letters_alone_when_told_to() {
    let of = |text: &str, more: Value| {
        let mut body = json!({"query": text, "fuzziness": 1});
        for (k, v) in more.as_object().unwrap() {
            body[k] = v.clone();
        }
        json!({"match": {"title": body}})
    };
    check(&[
        (of("buick", json!({})), "123"),
        (of("buick", json!({"prefix_length": 1})), ""),
        (of("quicj", json!({"prefix_length": 1})), "123"),
        (of("quicj", json!({"prefix_length": 4})), "123"),
        // Nothing is left to be wrong in.
        (of("quicj", json!({"prefix_length": 5})), ""),
        (of("quikc", json!({})), "123"),
        (of("quikc", json!({"fuzzy_transpositions": false})), ""),
        (of("quikc", json!({"fuzzy_transpositions": false, "prefix_length": 2})), ""),
        (of("quikc", json!({"prefix_length": 2})), "123"),
        (
            json!({"fuzzy": {"title": {"value": "buick", "fuzziness": 1, "prefix_length": 1}}}),
            "",
        ),
        (
            json!({"fuzzy": {"title": {"value": "quikc", "fuzziness": 1, "transpositions": false}}}),
            "",
        ),
        // Four letters are left alone by plain AUTO here, and not by this.
        (json!({"match": {"title": {"query": "slox", "fuzziness": "AUTO:3,6"}}}), "4"),
    ])
    .await;
}

#[tokio::test]
async fn the_text_is_analysed_as_asked_and_may_come_to_nothing() {
    check(&[
        (
            json!({"match": {"title": {"query": "quick panda", "analyzer": "keyword"}}}),
            "",
        ),
        (
            json!({"match": {"title": {"query": "panda", "analyzer": "keyword"}}}),
            "3",
        ),
        (json!({"match": {"title": {"query": "!!"}}}), ""),
        (
            json!({"match": {"title": {"query": "!!", "zero_terms_query": "all"}}}),
            "1234",
        ),
        (
            json!({"match_phrase": {"title": {"query": "!!", "zero_terms_query": "all"}}}),
            "1234",
        ),
        (
            json!({"multi_match": {"query": "!!", "fields": ["title", "last"],
                                   "type": "cross_fields", "zero_terms_query": "all"}}),
            "1234",
        ),
    ])
    .await;
    for (name, app, _dir) in engines().await {
        let query = json!({"match": {"title": {"query": "a", "analyzer": "nonesuch"}}});
        let (status, out) = search(&app, &query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {out}");
        assert!(out.to_string().contains("nonesuch"), "{name}: {out}");
    }
}

#[tokio::test]
async fn a_day_is_a_whole_day() {
    let of = |bounds: Value| json!({"range": {"at": bounds}});
    check(&[
        (of(json!({"gte": "2024-01-31", "lte": "2024-01-31"})), "12"),
        (of(json!({"gt": "2024-01-31"})), "3"),
        (of(json!({"lt": "2024"})), "4"),
        (
            of(json!({"gte": "2024-02-01", "time_zone": "+05:30"})),
            "23",
        ),
        (
            of(json!({"gte": 1_706_745_600, "format": "epoch_second"})),
            "3",
        ),
        (json!({"term": {"at": "2024-01-31"}}), "12"),
        (json!({"terms": {"at": ["2024-02-01", "2023-12-31"]}}), "34"),
    ])
    .await;
}

/// The score each document ends up with, by id.
fn scores(out: &Value) -> Vec<(String, f64)> {
    let mut all: Vec<(String, f64)> = out["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["_id"].as_str().unwrap().into(),
                h["_score"].as_f64().unwrap(),
            )
        })
        .collect();
    all.sort_by(|a, b| a.0.cmp(&b.0));
    all
}

#[tokio::test]
async fn a_function_score_combines_as_asked() {
    let functions = json!([
        {"filter": {"term": {"tag": "a"}}, "weight": 3},
        {"filter": {"range": {"at": {"lte": "2024-01-31"}}}, "field_value_factor": {"field": "n"}}
    ]);
    let of = |more: Value| {
        let mut body = json!({"query": {"match_all": {}}, "functions": functions});
        for (k, v) in more.as_object().unwrap() {
            body[k] = v.clone();
        }
        json!({ "function_score": body })
    };
    let cases = [
        (of(json!({})), [3.0, 2.0, 3.0, 4.0]),
        (of(json!({"score_mode": "sum"})), [4.0, 2.0, 3.0, 4.0]),
        (of(json!({"score_mode": "first"})), [3.0, 2.0, 3.0, 4.0]),
        (of(json!({"score_mode": "min"})), [1.0, 2.0, 3.0, 4.0]),
        (of(json!({"score_mode": "avg"})), [1.0, 2.0, 1.0, 4.0]),
        (of(json!({"max_boost": 2.5})), [2.5, 2.0, 2.5, 2.5]),
        (of(json!({"boost_mode": "avg"})), [2.0, 1.5, 2.0, 2.5]),
        (of(json!({"boost_mode": "min"})), [1.0; 4]),
        (of(json!({"boost": 2})), [6.0, 4.0, 6.0, 8.0]),
        (
            json!({"boosting": {"positive": {"match_all": {}}, "negative": {"term": {"tag": "b"}},
                                "negative_boost": 0.25}}),
            [1.0, 0.25, 0.25, 1.0],
        ),
    ];
    for (name, app, _dir) in engines().await {
        for (query, want) in &cases {
            let (status, out) = search(&app, query).await;
            assert_eq!(status, StatusCode::OK, "{name}: {query}: {out}");
            let got = scores(&out);
            assert_eq!(got.len(), 4, "{name}: {query}");
            for ((id, got), want) in got.iter().zip(want) {
                assert!(
                    (got - want).abs() < 1e-5,
                    "{name}: {query}: {id} has {got}, not {want}"
                );
            }
        }
    }
}

/// What is neither done nor harmless is said.
#[tokio::test]
async fn what_is_left_out_is_reported() {
    let (_, app, _dir) = engines().await.remove(1);
    let (status, out) = search(
        &app,
        &json!({"match": {"title": {"query": "fox", "_name": "x"}}}),
    )
    .await;
    assert_eq!((status, ids(&out).as_str()), (StatusCode::OK, "1"));
    assert_eq!(out["wagon_notes"][0]["key"], "query._name", "{out}");

    let index = json!({
        "settings": {"index": {"similarity": {"default": {"type": "boolean"}}}},
        "mappings": {"properties": {
            "a": {"type": "text", "copy_to": "all", "norms": false},
            "b": {"type": "keyword", "normalizer": "lowercase", "ignore_above": 256},
            "c": {"type": "long", "null_value": 0},
            "all": {"type": "text", "similarity": "boolean"},
        }}
    });
    let (status, out) = call(&app, "PUT", "/other", index.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let mut noted: Vec<String> = out["wagon_notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            format!(
                "{} {}",
                n["field"].as_str().unwrap(),
                n["type"].as_str().unwrap()
            )
        })
        .collect();
    noted.sort();
    assert_eq!(
        noted,
        [
            "a `copy_to`: \"all\"",
            "all `similarity`: \"boolean\"",
            "b `normalizer`: \"lowercase\"",
            "c `null_value`: 0",
            "settings.index.similarity {\"default\":{\"type\":\"boolean\"}}",
        ]
    );
}
