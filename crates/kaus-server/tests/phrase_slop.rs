//! Sloppy-phrase semantics, against the real engine.
//!
//! Differential testing against OpenSearch 2.17.1 (`crates/kaus-parity`,
//! `docs/benchmarks.md`) turned up two divergences in sloppy phrases. Both
//! come from Tantivy's phrase scorer, below Kaus, so neither is fixed here.
//! These tests state the behaviour Kaus should have, and are `#[ignore]`d so
//! the suite stays green while the divergence stays visible and runnable:
//!
//!     cargo test -p kaus-server --test phrase_slop -- --ignored
//!
//! `slop_is_honoured_for_distinct_terms` is NOT ignored: it passes today and
//! guards the part that is correct, so a fix for the repeated-term case cannot
//! quietly break it.

use kaus_server::config::Config;
use serde_json::{json, Value};

async fn post(base: &str, path: &str, body: Value) -> Value {
    reqwest::Client::new()
        .post(format!("{base}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn schema() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crates/kaus-server has two ancestors")
        .join("examples/posts-schema.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// An index holding exactly the given titles, keyed `d0..`.
async fn corpus(titles: &[&str]) -> (String, tempfile::TempDir, kaus_server::Running) {
    let dir = tempfile::tempdir().unwrap();
    let running = kaus_server::start(Config::for_test(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = format!("http://{}", running.addr);
    reqwest::Client::new()
        .put(format!("{base}/v1/indices/posts"))
        .json(&schema())
        .send()
        .await
        .unwrap();

    let ndjson: String = titles
        .iter()
        .enumerate()
        .map(|(i, title)| {
            serde_json::to_string(&json!({"op": "index", "doc": {
                "id": format!("d{i}"),
                "title": title,
                "body": "b",
                "author_id": "a1",
                "author_name": "A",
                "language": "en",
                "created_at": 1_767_225_600_000i64,
                "tags": ["t"],
                "published": true,
            }}))
            .unwrap()
                + "\n"
        })
        .collect();
    reqwest::Client::new()
        .post(format!("{base}/v1/indices/posts/_bulk?refresh=true"))
        .header("content-type", "application/x-ndjson")
        .body(ndjson)
        .send()
        .await
        .unwrap();
    (base, dir, running)
}

async fn phrase_ids(base: &str, text: &str, slop: u32) -> Vec<String> {
    let res = post(
        base,
        "/v1/indices/posts/_search",
        json!({
            "index": "posts",
            "query": {"type": "phrase", "field": "title", "text": text, "slop": slop},
            "size": 20,
        }),
    )
    .await;
    let mut ids: Vec<String> = res["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("no hits array in {res}"))
        .iter()
        .map(|h| h["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

async fn phrase_scored(base: &str, text: &str, slop: u32) -> Vec<(String, f64)> {
    let res = post(
        base,
        "/v1/indices/posts/_search",
        json!({
            "index": "posts",
            "query": {"type": "phrase", "field": "title", "text": text, "slop": slop},
            "size": 20,
        }),
    )
    .await;
    res["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["id"].as_str().unwrap().to_string(),
                h["score"].as_f64().unwrap(),
            )
        })
        .collect()
}

/// The part that works: with distinct terms, each unit of slop admits exactly
/// one more gap. This one runs in the normal suite.
#[tokio::test]
async fn slop_is_honoured_for_distinct_terms() {
    let (base, _dir, _run) = corpus(&[
        "alpha beta",       // d0, exact
        "alpha x beta",     // d1, gap 1
        "alpha x y beta",   // d2, gap 2
        "alpha x y z beta", // d3, gap 3
    ])
    .await;

    assert_eq!(phrase_ids(&base, "alpha beta", 0).await, ["d0"]);
    assert_eq!(phrase_ids(&base, "alpha beta", 1).await, ["d0", "d1"]);
    assert_eq!(phrase_ids(&base, "alpha beta", 2).await, ["d0", "d1", "d2"]);
    assert_eq!(
        phrase_ids(&base, "alpha beta", 3).await,
        ["d0", "d1", "d2", "d3"]
    );
}

/// KNOWN DIVERGENCE 1 -- a repeated term makes slop a no-op.
///
/// `"aa aa"` at slop 1 should reach a gap of one and no further. Kaus returns
/// every document that holds the term twice at any distance, so a sloppy
/// phrase over a repeated term matches far too much. Measured against
/// OpenSearch on a 50k corpus: 8,200 matches against 7,711.
///
/// Distinct terms are unaffected, which is why this is a repeated-term bug in
/// the phrase scorer rather than slop being dropped on the way in.
#[tokio::test]
#[ignore = "known divergence: slop is ignored when the phrase repeats a term"]
async fn slop_is_honoured_for_a_repeated_term() {
    let (base, _dir, _run) = corpus(&[
        "aa aa",       // d0, exact
        "aa x aa",     // d1, gap 1
        "aa x y aa",   // d2, gap 2
        "aa x y z aa", // d3, gap 3
    ])
    .await;

    assert_eq!(phrase_ids(&base, "aa aa", 0).await, ["d0"]);
    assert_eq!(
        phrase_ids(&base, "aa aa", 1).await,
        ["d0", "d1"],
        "slop 1 should reach a gap of one and stop"
    );
    assert_eq!(
        phrase_ids(&base, "aa aa", 2).await,
        ["d0", "d1", "d2"],
        "slop 2 should reach a gap of two and stop"
    );
}

/// KNOWN DIVERGENCE 2 -- a transposed phrase scores like an exact one.
///
/// Lucene charges two units of slop for a transposition and damps the score by
/// `1/(1+distance)`, so `"beta alpha"` ranks below a gap of one. Kaus gives it
/// the same score as the exact phrase, so it ties for the top of page one.
/// Totals agree; only the order differs, which is the kind of divergence that
/// shows up as a reordered first page rather than as an error.
#[tokio::test]
#[ignore = "known divergence: a transposed phrase is not penalised"]
async fn a_transposed_phrase_ranks_below_a_gap_of_one() {
    let (base, _dir, _run) = corpus(&[
        "alpha beta",   // d0, exact
        "alpha x beta", // d1, gap 1
        "beta alpha",   // d2, transposed
    ])
    .await;

    let scored = phrase_scored(&base, "alpha beta", 3).await;
    let score = |id: &str| {
        scored
            .iter()
            .find(|(d, _)| d == id)
            .unwrap_or_else(|| panic!("{id} missing from {scored:?}"))
            .1
    };

    assert!(
        score("d0") > score("d2"),
        "an exact phrase should outrank a transposed one: exact {}, transposed {}",
        score("d0"),
        score("d2")
    );
    assert!(
        score("d1") > score("d2"),
        "a gap of one should outrank a transposition, which Lucene charges two: \
         gap-of-one {}, transposed {}",
        score("d1"),
        score("d2")
    );
}
