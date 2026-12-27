//! Index templates, rollover, and the write index an alias needs for both.
//!
//! These drive the router the way a log shipper and a retention job would:
//! register a template, write to an index nobody created, roll the alias on
//! when the index has had enough. The round trip is the point -- each piece
//! works on its own in the unit tests beside the code, and what is tested
//! here is that they add up to the sequence an operator actually performs.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::routes::es_templates::Templates;
use wagon_api::{router, AppState, MemEngine};

fn app() -> Router {
    router(AppState::new(Arc::new(MemEngine::new())))
}

/// A router whose templates are the ones on disk under `dir`, so that
/// "restart" means what it says: the second router reads what the first one
/// wrote. The engine is still in memory, because what is being tested is
/// whether the template file survives, not whether the documents do.
fn app_on(dir: &std::path::Path) -> Router {
    let mut state = AppState::new(Arc::new(MemEngine::new()));
    state.templates = Arc::new(Templates::load(Some(dir)));
    router(state)
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    let req = match body {
        Some(b) => req.body(Body::from(b.to_string())).unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, json)
}

fn logs_template() -> Value {
    json!({
        "index_patterns": ["logs-*"],
        "priority": 100,
        "template": {
            "settings": {"index": {"number_of_shards": 4}},
            "mappings": {"properties": {
                "msg": {"type": "text"},
                "level": {"type": "keyword"}
            }}
        }
    })
}

// --------------------------------------------------- the template lifecycle ---

#[tokio::test]
async fn a_template_can_be_put_read_listed_and_deleted() {
    let app = app();

    let (status, body) = call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["acknowledged"], json!(true));

    let (status, body) = call(&app, "GET", "/_index_template/logs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["index_templates"][0]["name"], "logs");
    assert_eq!(
        body["index_templates"][0]["index_template"]["index_patterns"][0],
        "logs-*"
    );

    let (status, body) = call(&app, "GET", "/_index_template", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["index_templates"].as_array().unwrap().len(), 1);

    let (status, _) = call(&app, "DELETE", "/_index_template/logs", None).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(&app, "GET", "/_index_template/logs", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], "index_not_found_exception");

    let (status, _) = call(&app, "DELETE", "/_index_template/logs", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_template_that_governs_nothing_is_refused_at_registration() {
    let app = app();
    let (status, body) = call(
        &app,
        "PUT",
        "/_index_template/broken",
        Some(json!({"priority": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("index_patterns"),
        "{body}"
    );
}

#[tokio::test]
async fn templates_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let app = app_on(dir.path());
        let (status, _) = call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;
        assert_eq!(status, StatusCode::OK);
    }
    let reopened = app_on(dir.path());
    let (status, body) = call(&reopened, "GET", "/_index_template/logs", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["index_templates"][0]["index_template"]["priority"],
        json!(100)
    );
}

// ---------------------------------------- what a template does to an index ---

#[tokio::test]
async fn writing_to_an_index_a_template_governs_creates_it() {
    let app = app();
    call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;

    let (status, body) = call(
        &app,
        "PUT",
        "/logs-2024/_doc/1?refresh=true",
        Some(json!({"msg": "hello", "level": "info"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // The template's shard count, not the default of one.
    let (status, info) = call(&app, "GET", "/v1/indices/logs-2024", None).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["schema"]["shards"], json!(4));

    let (_, mapping) = call(&app, "GET", "/logs-2024/_mapping", None).await;
    let props = &mapping["logs-2024"]["mappings"]["properties"];
    assert_eq!(props["msg"]["type"], "text");
    assert_eq!(props["level"]["type"], "keyword");
}

/// The whole reason a template beats inference: `level` would be inferred as
/// analysed text from the string `"info"`, which cannot be aggregated on.
#[tokio::test]
async fn a_template_beats_what_the_first_document_would_have_implied() {
    let app = app();
    call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;
    call(
        &app,
        "PUT",
        "/logs-2024/_doc/1?refresh=true",
        Some(json!({"msg": "hello", "level": "info"})),
    )
    .await;

    let (_, mapping) = call(&app, "GET", "/logs-2024/_mapping", None).await;
    assert_eq!(
        mapping["logs-2024"]["mappings"]["properties"]["level"]["type"], "keyword",
        "inference would have made this `text`; the template said keyword"
    );
}

#[tokio::test]
async fn inference_still_fills_in_the_fields_a_template_does_not_name() {
    let app = app();
    call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;
    let (status, body) = call(
        &app,
        "PUT",
        "/logs-2024/_doc/1?refresh=true",
        Some(json!({"msg": "hello", "level": "info", "latency_ms": 12})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (_, mapping) = call(&app, "GET", "/logs-2024/_mapping", None).await;
    let props = &mapping["logs-2024"]["mappings"]["properties"];
    assert_eq!(props["level"]["type"], "keyword", "the template's answer");
    assert_eq!(
        props["latency_ms"]["type"], "long",
        "inferred from the value"
    );
}

#[tokio::test]
async fn an_index_no_template_governs_is_still_not_created_by_writing_to_it() {
    let app = app();
    call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;
    let (status, body) = call(
        &app,
        "PUT",
        "/metrics-2024/_doc/1",
        Some(json!({"msg": "hello"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["type"], "index_not_found_exception");
}

#[tokio::test]
async fn a_bulk_batch_creates_the_templated_index_once() {
    let app = app();
    call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;

    let lines = (1..=3)
        .map(|i| {
            format!(
                "{{\"index\":{{\"_index\":\"logs-2024\",\"_id\":\"{i}\"}}}}\n\
                 {{\"msg\":\"m{i}\",\"level\":\"info\"}}\n"
            )
        })
        .collect::<String>();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_bulk?refresh=true")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(lines))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["errors"], json!(false), "{body}");

    let (_, count) = call(&app, "POST", "/logs-2024/_count", Some(json!({}))).await;
    assert_eq!(count["count"], json!(3));
}

#[tokio::test]
async fn creating_an_index_with_no_mappings_takes_the_template() {
    let app = app();
    call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;

    let (status, _) = call(&app, "PUT", "/logs-a", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, info) = call(&app, "GET", "/v1/indices/logs-a", None).await;
    assert_eq!(info["schema"]["shards"], json!(4));

    // A body that declares its own mappings is used as sent: the request in
    // front of the server is more specific than a pattern.
    let (status, _) = call(
        &app,
        "PUT",
        "/logs-b",
        Some(json!({"mappings": {"properties": {"body": {"type": "text"}}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, info) = call(&app, "GET", "/v1/indices/logs-b", None).await;
    assert_eq!(info["schema"]["shards"], json!(1));
    let (_, mapping) = call(&app, "GET", "/logs-b/_mapping", None).await;
    assert!(mapping["logs-b"]["mappings"]["properties"]["level"].is_null());
}

#[tokio::test]
async fn the_highest_priority_template_is_the_one_that_applies() {
    let app = app();
    call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;
    call(
        &app,
        "PUT",
        "/_index_template/logs-eu",
        Some(json!({
            "index_patterns": ["logs-eu-*"],
            "priority": 500,
            "template": {"settings": {"index": {"number_of_shards": 2}}}
        })),
    )
    .await;

    call(&app, "PUT", "/logs-eu-1", Some(json!({}))).await;
    let (_, info) = call(&app, "GET", "/v1/indices/logs-eu-1", None).await;
    assert_eq!(info["schema"]["shards"], json!(2));

    call(&app, "PUT", "/logs-us-1", Some(json!({}))).await;
    let (_, info) = call(&app, "GET", "/v1/indices/logs-us-1", None).await;
    assert_eq!(info["schema"]["shards"], json!(4));
}

// -------------------------------------------------- the alias's write index ---

async fn seed_rollover(app: &Router) {
    call(
        app,
        "PUT",
        "/logs-000001",
        Some(json!({"mappings": {"properties": {"msg": {"type": "text"}}}})),
    )
    .await;
    let (status, body) = call(
        app,
        "POST",
        "/_aliases",
        Some(json!({"actions": [
            {"add": {"index": "logs-000001", "alias": "logs", "is_write_index": true}}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn an_alias_over_two_indices_writes_to_the_one_marked_and_reads_both() {
    let app = app();
    seed_rollover(&app).await;
    call(
        &app,
        "PUT",
        "/logs-000002",
        Some(json!({"mappings": {"properties": {"msg": {"type": "text"}}}})),
    )
    .await;
    call(
        &app,
        "POST",
        "/_aliases",
        Some(json!({"actions": [
            {"add": {"index": "logs-000002", "alias": "logs", "is_write_index": true}}
        ]})),
    )
    .await;

    // The write lands in the marked index, not the other one.
    let (status, body) = call(
        &app,
        "PUT",
        "/logs/_doc/1?refresh=true",
        Some(json!({"msg": "hello"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, count) = call(&app, "POST", "/logs-000002/_count", Some(json!({}))).await;
    assert_eq!(count["count"], json!(1));
    let (_, count) = call(&app, "POST", "/logs-000001/_count", Some(json!({}))).await;
    assert_eq!(count["count"], json!(0));

    // And the mark is visible where a client looks for it.
    let (_, aliases) = call(&app, "GET", "/_alias/logs", None).await;
    assert_eq!(
        aliases["logs-000002"]["aliases"]["logs"]["is_write_index"],
        json!(true)
    );
    assert!(aliases["logs-000001"]["aliases"]["logs"]["is_write_index"].is_null());
}

#[tokio::test]
async fn an_alias_over_two_indices_with_no_mark_cannot_be_written_through() {
    let app = app();
    for index in ["logs-000001", "logs-000002"] {
        call(
            &app,
            "PUT",
            &format!("/{index}"),
            Some(json!({"mappings": {"properties": {"msg": {"type": "text"}}}})),
        )
        .await;
        call(
            &app,
            "POST",
            "/_aliases",
            Some(json!({"actions": [{"add": {"index": index, "alias": "logs"}}]})),
        )
        .await;
    }
    let (status, body) = call(&app, "PUT", "/logs/_doc/1", Some(json!({"msg": "x"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("is_write_index"),
        "{body}"
    );
}

// --------------------------------------------------------------- rollover ---

#[tokio::test]
async fn a_rollover_whose_conditions_are_not_met_changes_nothing() {
    let app = app();
    seed_rollover(&app).await;
    call(
        &app,
        "PUT",
        "/logs/_doc/1?refresh=true",
        Some(json!({"msg": "hello"})),
    )
    .await;

    let (status, body) = call(
        &app,
        "POST",
        "/logs/_rollover",
        Some(json!({"conditions": {"max_docs": 1000}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rolled_over"], json!(false));
    assert_eq!(body["old_index"], "logs-000001");
    assert_eq!(body["new_index"], "logs-000002");
    assert_eq!(body["conditions"]["[max_docs: 1000]"], json!(false));

    // Nothing was created and the writes have not moved.
    let (status, _) = call(&app, "GET", "/v1/indices/logs-000002", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, aliases) = call(&app, "GET", "/_alias/logs", None).await;
    assert!(aliases["logs-000002"].is_null());
}

#[tokio::test]
async fn a_rollover_whose_condition_is_met_moves_the_writes_on() {
    let app = app();
    seed_rollover(&app).await;
    call(
        &app,
        "PUT",
        "/logs/_doc/1?refresh=true",
        Some(json!({"msg": "hello"})),
    )
    .await;

    let (status, body) = call(
        &app,
        "POST",
        "/logs/_rollover",
        Some(json!({"conditions": {"max_docs": 1}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rolled_over"], json!(true), "{body}");
    assert_eq!(body["old_index"], "logs-000001");
    assert_eq!(body["new_index"], "logs-000002");
    assert_eq!(body["conditions"]["[max_docs: 1]"], json!(true));

    // The new index exists, carries the old one's schema, and is where the
    // next write goes.
    let (status, info) = call(&app, "GET", "/v1/indices/logs-000002", None).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert!(info["schema"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["name"] == "msg"));

    call(
        &app,
        "PUT",
        "/logs/_doc/2?refresh=true",
        Some(json!({"msg": "later"})),
    )
    .await;
    let (_, count) = call(&app, "POST", "/logs-000002/_count", Some(json!({}))).await;
    assert_eq!(
        count["count"],
        json!(1),
        "the write did not follow the alias"
    );
    let (_, count) = call(&app, "POST", "/logs-000001/_count", Some(json!({}))).await;
    assert_eq!(count["count"], json!(1), "the old index kept what it had");

    // The old index is still in the alias, so a read sees both.
    let (_, aliases) = call(&app, "GET", "/_alias/logs", None).await;
    assert!(!aliases["logs-000001"].is_null());
    assert_eq!(
        aliases["logs-000002"]["aliases"]["logs"]["is_write_index"],
        json!(true)
    );
}

#[tokio::test]
async fn no_conditions_at_all_rolls_over_now() {
    let app = app();
    seed_rollover(&app).await;
    let (status, body) = call(&app, "POST", "/logs/_rollover", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rolled_over"], json!(true));
    assert_eq!(body["conditions"], json!({}));
}

#[tokio::test]
async fn a_dry_run_reports_and_changes_nothing() {
    let app = app();
    seed_rollover(&app).await;
    call(
        &app,
        "PUT",
        "/logs/_doc/1?refresh=true",
        Some(json!({"msg": "hello"})),
    )
    .await;

    let (status, body) = call(
        &app,
        "POST",
        "/logs/_rollover?dry_run=true",
        Some(json!({"conditions": {"max_docs": 1}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dry_run"], json!(true));
    assert_eq!(body["rolled_over"], json!(false));
    assert_eq!(
        body["conditions"]["[max_docs: 1]"],
        json!(true),
        "a dry run still has to say what it would have decided"
    );

    let (status, _) = call(&app, "GET", "/v1/indices/logs-000002", None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a dry run created the next index"
    );
    let (_, aliases) = call(&app, "GET", "/_alias/logs", None).await;
    assert_eq!(
        aliases["logs-000001"]["aliases"]["logs"]["is_write_index"],
        json!(true)
    );
}

#[tokio::test]
async fn a_rollover_can_name_the_new_index() {
    let app = app();
    seed_rollover(&app).await;
    let (status, body) = call(&app, "POST", "/logs/_rollover/logs-restarted", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["new_index"], "logs-restarted");
    assert_eq!(body["rolled_over"], json!(true));

    call(
        &app,
        "PUT",
        "/logs/_doc/1?refresh=true",
        Some(json!({"msg": "hello"})),
    )
    .await;
    let (_, count) = call(&app, "POST", "/logs-restarted/_count", Some(json!({}))).await;
    assert_eq!(count["count"], json!(1));
}

#[tokio::test]
async fn a_rollover_of_a_name_that_is_not_an_alias_says_so() {
    let app = app();
    call(
        &app,
        "PUT",
        "/logs-000001",
        Some(json!({"mappings": {"properties": {"msg": {"type": "text"}}}})),
    )
    .await;
    let (status, body) = call(&app, "POST", "/logs-000001/_rollover", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["reason"].as_str().unwrap().contains("alias"),
        "{body}"
    );
}

#[tokio::test]
async fn a_write_index_with_no_counter_has_no_name_to_roll_onto() {
    let app = app();
    call(
        &app,
        "PUT",
        "/journal",
        Some(json!({"mappings": {"properties": {"msg": {"type": "text"}}}})),
    )
    .await;
    call(
        &app,
        "POST",
        "/_aliases",
        Some(json!({"actions": [
            {"add": {"index": "journal", "alias": "j", "is_write_index": true}}
        ]})),
    )
    .await;
    let (status, body) = call(&app, "POST", "/j/_rollover", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let reason = body["error"]["reason"].as_str().unwrap();
    assert!(reason.contains("-000001"), "{reason}");
    assert!(reason.contains("_rollover/"), "{reason}");
}

#[tokio::test]
async fn a_condition_wagon_cannot_evaluate_is_refused_rather_than_ignored() {
    let app = app();
    seed_rollover(&app).await;
    let (status, body) = call(
        &app,
        "POST",
        "/logs/_rollover",
        Some(json!({"conditions": {"max_primary_shard_docs": 100}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("max_primary_shard_docs"),
        "{body}"
    );
}

/// Template, alias, write, roll: the whole arrangement a log pipeline sets up
/// once and then leaves running.
#[tokio::test]
async fn a_template_with_an_alias_rolls_over_end_to_end() {
    let app = app();
    call(
        &app,
        "PUT",
        "/_index_template/logs",
        Some(json!({
            "index_patterns": ["logs-*"],
            "priority": 100,
            "template": {
                "settings": {"index": {"number_of_shards": 1}},
                "mappings": {"properties": {"level": {"type": "keyword"}}},
                "aliases": {"logs": {"is_write_index": true}}
            }
        })),
    )
    .await;

    // Nobody creates the first index: the shipper writes to it.
    let (status, body) = call(
        &app,
        "PUT",
        "/logs-000001/_doc/1?refresh=true",
        Some(json!({"level": "info"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // And the template's alias is already pointing at it.
    let (_, aliases) = call(&app, "GET", "/_alias/logs", None).await;
    assert_eq!(
        aliases["logs-000001"]["aliases"]["logs"]["is_write_index"],
        json!(true),
        "{aliases}"
    );

    let (status, body) = call(
        &app,
        "POST",
        "/logs/_rollover",
        Some(json!({"conditions": {"max_docs": 1}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rolled_over"], json!(true), "{body}");
    assert_eq!(body["new_index"], "logs-000002");

    // The new index took the template, keyword and all, and writes follow.
    let (_, mapping) = call(&app, "GET", "/logs-000002/_mapping", None).await;
    assert_eq!(
        mapping["logs-000002"]["mappings"]["properties"]["level"]["type"],
        "keyword"
    );
    call(
        &app,
        "PUT",
        "/logs/_doc/2?refresh=true",
        Some(json!({"level": "warn"})),
    )
    .await;
    let (_, count) = call(&app, "POST", "/logs-000002/_count", Some(json!({}))).await;
    assert_eq!(count["count"], json!(1));
}

/// `GET /{index}/_settings` must report the shard count the index actually
/// has.
///
/// It used to answer the literal "1" for every index, under a comment saying
/// Wagon had no shards, and it kept answering "1" after shards arrived. The
/// failure is quiet and lands exactly on someone migrating: they create an
/// index with `number_of_shards: 8`, get their eight shards, read the
/// settings back to check, see one, and conclude the setting was ignored.
/// A template that sets the shard count is the same story one step removed.
#[tokio::test]
async fn settings_report_the_shard_count_the_index_really_has() {
    let app = app();

    for n in [1u64, 4, 8] {
        let index = format!("shards{n}");
        let (status, _) = call(
            &app,
            "PUT",
            &format!("/{index}"),
            Some(json!({
                "settings": {"index": {"number_of_shards": n}},
                "mappings": {"properties": {"id": {"type": "keyword"}}}
            })),
        )
        .await;
        assert_eq!(status, 200, "creating {index}");

        let (status, body) = call(&app, "GET", &format!("/{index}/_settings"), None).await;
        assert_eq!(status, 200, "reading settings of {index}");
        assert_eq!(
            body[&index]["settings"]["index"]["number_of_shards"],
            json!(n.to_string()),
            "{index} reported the wrong shard count: {body}"
        );
    }

    // And a template that carries the setting reaches the index it creates.
    // The body has to be empty: a request that declares its own mappings is
    // used as sent, because the request in front of the server is more
    // specific than a pattern. That is deliberate, and differs from
    // Elasticsearch, which merges the two.
    let (status, _) = call(&app, "PUT", "/_index_template/logs", Some(logs_template())).await;
    assert_eq!(status, 200, "putting the template");
    let (status, _) = call(&app, "PUT", "/logs-2026.01.01", Some(json!({}))).await;
    assert_eq!(status, 200, "creating a templated index");
    let (_, body) = call(&app, "GET", "/logs-2026.01.01/_settings", None).await;
    assert_eq!(
        body["logs-2026.01.01"]["settings"]["index"]["number_of_shards"],
        json!("4"),
        "the template's shard count did not reach the index: {body}"
    );
}

fn part(template: Value) -> Option<Value> {
    Some(json!({ "template": template }))
}

#[tokio::test]
async fn an_index_is_made_from_the_parts_its_template_names() {
    let app = app();
    for (name, body) in [
        (
            "base",
            part(json!({
                "settings": {"number_of_shards": 2},
                "mappings": {"properties": {
                    "at": {"type": "date"},
                    "host": {"properties": {"name": {"type": "keyword"}}},
                    "level": {"type": "text", "analyzer": "english"}
                }},
                "aliases": {"everything": {}}
            })),
        ),
        (
            "levels",
            part(json!({
                "settings": {"index.number_of_shards": 3},
                "mappings": {"properties": {
                    "host": {"properties": {"ip": {"type": "keyword"}}},
                    "level": {"type": "keyword"}
                }}
            })),
        ),
    ] {
        let (status, body) = call(&app, "PUT", &format!("/_component_template/{name}"), body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = call(
        &app,
        "PUT",
        "/_index_template/logs",
        Some(json!({
            "index_patterns": ["logs-*"],
            "composed_of": ["base", "levels"],
            "template": {"mappings": {"properties": {"msg": {"type": "text"}}}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = call(&app, "POST", "/logs-1/_doc", Some(json!({"msg": "hello"}))).await;
    assert!(status.is_success(), "{body}");
    let (_, body) = call(&app, "GET", "/logs-1", None).await;
    let index = &body["logs-1"];
    // The later part wins, whichever way each spelled the setting.
    assert_eq!(index["settings"]["index"]["number_of_shards"], "3");
    assert!(index["aliases"].get("everything").is_some(), "{body}");
    let (_, schema) = call(&app, "GET", "/v1/indices/logs-1", None).await;
    let text = schema.to_string();
    for field in ["at", "host.name", "host.ip", "level", "msg"] {
        assert!(text.contains(&format!("\"{field}\"")), "{field}: {text}");
    }
    // Taken whole from the later part: no analyzer left over from the first.
    assert!(!text.contains("english"), "{text}");

    // What comes back is what was sent, not what it was merged into.
    let (_, body) = call(&app, "GET", "/_index_template/logs", None).await;
    let stored = &body["index_templates"][0]["index_template"];
    assert_eq!(stored["composed_of"], json!(["base", "levels"]));
    assert!(stored["template"].get("settings").is_none());
    let (_, body) = call(&app, "GET", "/_component_template", None).await;
    assert_eq!(body["component_templates"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_part_that_is_missing_or_still_needed_is_refused() {
    let app = app();
    let logs = json!({"index_patterns": ["logs-*"], "composed_of": ["base"]});
    let (status, body) = call(&app, "PUT", "/_index_template/logs", Some(logs.clone())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("base"), "{body}");

    let mut excused = logs.clone();
    excused["ignore_missing_component_templates"] = json!(["base"]);
    let (status, body) = call(&app, "PUT", "/_index_template/logs", Some(excused)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let shape = part(json!({"mappings": {"properties": {"tenant": {"type": "keyword"}}}}));
    call(&app, "PUT", "/_component_template/base", shape).await;
    let (status, body) = call(
        &app,
        "PUT",
        "/_index_template/logs",
        Some(json!({
            "index_patterns": ["logs-*"],
            "composed_of": ["base"],
            "template": {"wagon": {"routing_field": "tenant"}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The template routes on a field only this part declares.
    let (status, body) = call(
        &app,
        "PUT",
        "/_component_template/base",
        part(json!({"mappings": {"properties": {}}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("`logs`"), "{body}");

    let (status, body) = call(&app, "DELETE", "/_component_template/base", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    call(&app, "DELETE", "/_index_template/logs", None).await;
    let (status, _) = call(&app, "DELETE", "/_component_template/base", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&app, "GET", "/_component_template/base", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn parts_survive_a_restart_and_a_file_from_before_them_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("index_templates.json"),
        json!({"templates": {"old": {"index_patterns": ["old-*"]}}}).to_string(),
    )
    .unwrap();
    let app = app_on(dir.path());
    let (status, _) = call(&app, "GET", "/_index_template/old", None).await;
    assert_eq!(status, StatusCode::OK);
    call(
        &app,
        "PUT",
        "/_component_template/base",
        part(json!({"settings": {"number_of_shards": 2}})),
    )
    .await;
    let app = app_on(dir.path());
    let (status, _) = call(&app, "GET", "/_component_template/base", None).await;
    assert_eq!(status, StatusCode::OK);
}
