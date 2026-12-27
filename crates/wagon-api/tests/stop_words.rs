//! Stop words, end to end: created over the Elasticsearch surface, dropped on
//! both sides of the index, and visible through `_analyze`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;
use wagon_api::{AppState, EngineOptions, TantivyEngine};

struct Fixture {
    app: Router,
    _dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    Fixture {
        app: wagon_api::router(AppState::new(Arc::new(engine))),
        _dir: dir,
    }
}

async fn send(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("infallible");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn corpus(app: &Router) {
    let (status, body) = send(
        app,
        "PUT",
        "/talks",
        json!({
            "settings": {"analysis": {"analyzer": {
                "titles": {"type": "english", "stopwords": "_english_"}
            }}},
            "mappings": {"properties": {
                "title": {"type": "text", "analyzer": "titles"},
                "raw": {"type": "text"}
            }}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (id, title) in [
        ("1", "The state of the art"),
        ("2", "State art collections"),
        ("3", "To be or not to be"),
    ] {
        let (status, body) = send(
            app,
            "PUT",
            &format!("/talks/_doc/{id}?refresh=true"),
            json!({"title": title, "raw": title}),
        )
        .await;
        assert!(status.is_success(), "{body}");
    }
}

async fn ids(app: &Router, query: Value) -> Vec<String> {
    let (status, body) = send(app, "POST", "/talks/_search", json!({"query": query})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|h| h["_id"].as_str().expect("id").to_string())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn a_stop_word_matches_nothing_and_the_words_around_it_still_do() {
    let f = fixture();
    corpus(&f.app).await;

    assert!(ids(&f.app, json!({"match": {"title": "the"}}))
        .await
        .is_empty());
    // The field beside it, on the default analyzer, keeps the word.
    assert_eq!(ids(&f.app, json!({"match": {"raw": "the"}})).await, ["1"]);
    // Required words are the ones left, so a stop word cannot fail an `and`.
    assert_eq!(
        ids(
            &f.app,
            json!({"match": {"title": {"query": "the collection of art", "operator": "and"}}})
        )
        .await,
        ["2"]
    );
    // Nothing but stop words is nothing, in the document and in the query.
    assert!(
        ids(&f.app, json!({"match": {"title": "to be or not to be"}}))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_phrase_keeps_the_gap_a_stop_word_left() {
    let f = fixture();
    corpus(&f.app).await;
    let phrase = |text: &str| json!({"match_phrase": {"title": text}});
    assert_eq!(ids(&f.app, phrase("state of the art")).await, ["1"]);
    assert_eq!(ids(&f.app, phrase("state art")).await, ["2"]);
    assert_eq!(
        ids(
            &f.app,
            json!({"match_phrase": {"title": {"query": "state art", "slop": 2}}})
        )
        .await,
        ["1", "2"]
    );
}

#[tokio::test]
async fn analyze_shows_what_the_index_does_with_its_own_analyzer() {
    let f = fixture();
    corpus(&f.app).await;
    for ask in [json!({"field": "title"}), json!({"analyzer": "titles"})] {
        let mut ask = ask;
        ask["text"] = json!("The running dogs");
        let (status, body) = send(&f.app, "POST", "/v1/indices/talks/_analyze", ask).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tokens: Vec<(&str, u64)> = body["tokens"]
            .as_array()
            .expect("tokens")
            .iter()
            .map(|t| {
                (
                    t["token"].as_str().unwrap(),
                    t["position"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(tokens, [("run", 1), ("dog", 2)]);
    }
}

#[tokio::test]
async fn a_list_that_could_not_work_is_refused_when_the_index_is_created() {
    let f = fixture();
    let create = |analyzer: Value, field: Value| {
        json!({
            "id_field": "id",
            "fields": [
                {"name": "id", "type": "keyword", "indexed": true, "stored": true, "fast": true},
                field
            ],
            "analyzers": [analyzer]
        })
    };
    let title = json!({"name": "title", "type": "text", "analyzer": "a", "indexed": true});
    let typed = json!({"name": "title", "type": "text", "analyzer": "a", "indexed": true,
                       "search_as_you_type": true});
    for (body, why) in [
        (
            create(
                json!({"name": "a", "base": "standard", "stopwords": ["of the"]}),
                title.clone(),
            ),
            "not one word",
        ),
        (
            create(
                json!({"name": "a", "base": "standard", "stopwords": ["_klingon_"]}),
                title.clone(),
            ),
            "_english_",
        ),
        (
            create(
                json!({"name": "a", "base": "keyword", "stopwords": ["the"]}),
                title,
            ),
            "can be added to `keyword`",
        ),
        (
            create(
                json!({"name": "a", "base": "standard", "stopwords": ["the"]}),
                typed,
            ),
            "search_as_you_type",
        ),
    ] {
        let (status, got) = send(&f.app, "PUT", "/v1/indices/bad", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{got}");
        assert!(got.to_string().contains(why), "{why}: {got}");
    }
}
