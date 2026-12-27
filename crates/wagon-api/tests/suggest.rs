//! Suggestions, over both engines and both surfaces.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;
use wagon_api::{router, AppState, EngineOptions, MemEngine, TantivyEngine};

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

/// The real engine and the reference one, holding the same documents.
async fn engines() -> (Vec<Router>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let tantivy = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    let apps = vec![
        router(AppState::new(Arc::new(tantivy))),
        router(AppState::new(Arc::new(MemEngine::new()))),
    ];
    for app in &apps {
        let (status, body) = send(
            app,
            "PUT",
            "/books",
            json!({
                "settings": {"number_of_shards": 3},
                "mappings": {"properties": {
                    "title": {"type": "text"},
                    "tag": {"type": "keyword"},
                    "pages": {"type": "long"}
                }}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for (id, title, tag) in [
            ("1", "Search engines", "databases"),
            ("2", "Search and sketch", "databases"),
            ("3", "The search for a sketch", "database"),
            ("4", "Researching engines", "art"),
            ("5", "Seraches", "art"),
            ("6", "Sketch sketch sketch", "art"),
            ("7", "Une étude", "art"),
        ] {
            let (status, body) = send(
                app,
                "PUT",
                &format!("/books/_doc/{id}?refresh=true"),
                json!({"title": title, "tag": tag, "pages": 1}),
            )
            .await;
            assert!(status.is_success(), "{body}");
        }
    }
    (apps, dir)
}

#[tokio::test]
async fn both_engines_suggest_the_same_words() {
    let (apps, _dir) = engines().await;
    for spec in [
        json!({"field": "title", "text": "serach engin"}),
        json!({"field": "title", "text": "serach", "max_edits": 1}),
        json!({"field": "title", "text": "skecth", "mode": "always", "sort": "frequency"}),
        json!({"field": "title", "text": "engines", "mode": "popular"}),
        json!({"field": "title", "text": "earch", "prefix_length": 0}),
        json!({"field": "title", "text": "the fro", "min_word_length": 3, "accuracy": 0.3}),
        json!({"field": "title", "text": "étdue"}),
        json!({"field": "tag", "text": "databse"}),
        json!({"field": "title", "text": ""}),
    ] {
        let mut answers = Vec::new();
        for app in &apps {
            let (status, body) = send(
                app,
                "POST",
                "/v1/indices/books/_suggest",
                json!({"s": spec}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{spec}: {body}");
            answers.push(body);
        }
        assert_eq!(answers[0], answers[1], "{spec}");
    }
}

#[tokio::test]
async fn a_search_carries_its_suggestions_back_the_way_elasticsearch_does() {
    let (apps, _dir) = engines().await;
    let app = &apps[0];
    let (status, body) = send(
        app,
        "POST",
        "/books/_search",
        json!({
            "query": {"match": {"title": "serach engines"}},
            "suggest": {
                "text": "serach engines",
                "fix": {"term": {"field": "title"}}
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"]["total"]["value"], 2, "{body}");
    let fix = &body["suggest"]["fix"];
    assert_eq!(fix[0]["text"], "serach");
    assert_eq!(
        (&fix[0]["offset"], &fix[0]["length"]),
        (&json!(0), &json!(6))
    );
    assert_eq!(fix[0]["options"][0]["text"], "search");
    assert_eq!(fix[0]["options"][0]["freq"], 3);
    // Held by the index, so not a mistake.
    assert_eq!(fix[1]["options"], json!([]));
    assert!(body.get("wagon_notes").is_none(), "{body}");

    // Asked for nothing else, it finds nothing else.
    let (_, body) = send(
        app,
        "POST",
        "/books/_search",
        json!({"suggest": {"fix": {"text": "skecth", "term": {"field": "title"}}}}),
    )
    .await;
    assert_eq!(body["hits"]["total"]["value"], 0, "{body}");
    assert_eq!(body["suggest"]["fix"][0]["options"][0]["text"], "sketch");
}

#[tokio::test]
async fn what_has_no_words_to_suggest_from_is_refused() {
    let (apps, _dir) = engines().await;
    for app in &apps {
        for (spec, why) in [
            (json!({"field": "pages", "text": "x"}), "text or keyword"),
            (json!({"field": "nope", "text": "x"}), "no such field"),
            (
                json!({"field": "title", "text": "x", "max_edits": 3}),
                "1 or 2",
            ),
            (
                json!({"field": "title", "text": "x".repeat(2_000)}),
                "over the limit",
            ),
        ] {
            let (status, body) = send(
                app,
                "POST",
                "/v1/indices/books/_suggest",
                json!({"s": spec}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(body.to_string().contains(why), "{why}: {body}");
        }
    }
}
