//! The dashboard, served over HTTP rather than inspected as files.
//!
//! `dashboard.rs` has unit tests for the pieces -- flag precedence, traversal,
//! MIME types -- and CI checks statically that every asset `index.html`
//! references exists on disk. Neither of those runs the server. What was
//! untested is the thing a user meets: ask for `/` with a browser's `Accept`
//! and get the page, ask with a client's and get the version banner, and have
//! `/_search` keep reaching the API with the dashboard mounted over the root.
//!
//! That last one is the sharp edge. The dashboard owns the fallback, so a
//! mistake in its path handling does not break the dashboard -- it quietly
//! starts answering API routes with HTML.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use std::sync::Arc;
use tower::ServiceExt;
use wagon_api::dashboard::{mount, DashboardConfig};
use wagon_api::{routes, AppState, MemEngine};

/// A dashboard directory with the shape the real one has.
fn dashboard_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("index.html"),
        "<!DOCTYPE html><title>wagon</title>",
    )
    .unwrap();
    std::fs::create_dir(d.path().join("css")).unwrap();
    std::fs::write(d.path().join("css/wagon.css"), ":root{--a:0}").unwrap();
    std::fs::create_dir(d.path().join("js")).unwrap();
    std::fs::write(d.path().join("js/app.js"), "export const x = 1;").unwrap();
    d
}

fn app(cfg: DashboardConfig) -> Router {
    mount(
        routes::router(AppState::new(Arc::new(MemEngine::new()))),
        cfg,
    )
}

async fn get(app: &Router, uri: &str, accept: &str) -> (StatusCode, String, String) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("accept", accept)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let ctype = res
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, ctype, String::from_utf8_lossy(&body).into_owned())
}

const BROWSER: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const CLIENT: &str = "application/json";

#[tokio::test]
async fn a_browser_asking_for_the_root_gets_the_page() {
    let d = dashboard_dir();
    let app = app(DashboardConfig {
        enabled: true,
        dir: d.path().to_path_buf(),
    });

    let (status, ctype, body) = get(&app, "/", BROWSER).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.starts_with("text/html"), "content-type was {ctype}");
    assert!(body.contains("<!DOCTYPE html>"), "body was {body}");
}

#[tokio::test]
async fn a_client_asking_for_the_root_gets_the_version_banner() {
    let d = dashboard_dir();
    let app = app(DashboardConfig {
        enabled: true,
        dir: d.path().to_path_buf(),
    });

    let (status, ctype, body) = get(&app, "/", CLIENT).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.contains("json"), "content-type was {ctype}");

    // The same banner an Elasticsearch client expects at the root. A client
    // that got the dashboard's HTML here would fail to parse it, which is the
    // whole reason the negotiation exists.
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["version"]["distribution"], "wagon");
    assert!(v["version"]["number"].is_string());
}

#[tokio::test]
async fn the_assets_the_page_references_are_served_with_the_right_types() {
    let d = dashboard_dir();
    let app = app(DashboardConfig {
        enabled: true,
        dir: d.path().to_path_buf(),
    });

    for (path, want_type, want_body) in [
        ("/css/wagon.css", "text/css", ":root"),
        ("/js/app.js", "javascript", "export const"),
    ] {
        let (status, ctype, body) = get(&app, path, "*/*").await;
        assert_eq!(status, StatusCode::OK, "{path} returned {status}");
        assert!(
            ctype.contains(want_type),
            "{path} was served as {ctype}, wanted {want_type}"
        );
        assert!(body.contains(want_body), "{path} body was {body}");
    }
}

#[tokio::test]
async fn the_api_still_answers_with_the_dashboard_mounted_over_the_root() {
    let d = dashboard_dir();
    let app = app(DashboardConfig {
        enabled: true,
        dir: d.path().to_path_buf(),
    });

    // A real API route, reached past the dashboard's fallback.
    let (status, ctype, _) = get(&app, "/_cluster/health", CLIENT).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.contains("json"), "/_cluster/health was {ctype}");
}

#[tokio::test]
async fn an_unknown_api_route_answers_as_the_api_even_to_a_browser() {
    let d = dashboard_dir();
    let app = app(DashboardConfig {
        enabled: true,
        dir: d.path().to_path_buf(),
    });

    // `_` prefixed paths belong to the API whatever the Accept header says:
    // a misspelt `_search` must not come back as a web page, because the
    // client reading it is a client.
    let (status, ctype, _) = get(&app, "/_serach", BROWSER).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        !ctype.starts_with("text/html"),
        "a misspelt API route answered as HTML: {ctype}"
    );
}

#[tokio::test]
async fn switched_off_the_root_is_the_banner_for_everyone() {
    let app = app(DashboardConfig {
        enabled: false,
        dir: std::path::PathBuf::from("/nonexistent"),
    });

    for accept in [BROWSER, CLIENT] {
        let (status, ctype, body) = get(&app, "/", accept).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            ctype.contains("json"),
            "with the dashboard off, Accept: {accept} got {ctype}"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["version"]["distribution"],
            "wagon"
        );
    }
}

#[tokio::test]
async fn a_traversal_out_of_the_dashboard_directory_is_refused_over_http() {
    let d = dashboard_dir();
    // Something to steal, one level up from the served directory.
    std::fs::write(
        d.path().parent().unwrap().join("wagon-secret.txt"),
        "secret",
    )
    .unwrap();

    let app = app(DashboardConfig {
        enabled: true,
        dir: d.path().to_path_buf(),
    });

    for uri in [
        "/../wagon-secret.txt",
        "/css/../../wagon-secret.txt",
        "/%2e%2e/wagon-secret.txt",
    ] {
        let (status, _, body) = get(&app, uri, "*/*").await;
        assert!(
            status != StatusCode::OK || !body.contains("secret"),
            "{uri} returned {status} with body {body}"
        );
    }
}

#[tokio::test]
async fn a_missing_dashboard_directory_says_so_without_crashing() {
    // The image sets WAGON_DASHBOARD_DIR; a binary run outside it has no such
    // directory, and must still answer rather than panic.
    let app = app(DashboardConfig {
        enabled: true,
        dir: std::path::PathBuf::from("/definitely/not/here"),
    });

    let (status, _, _) = get(&app, "/", BROWSER).await;
    assert!(
        status.is_client_error() || status.is_server_error() || status.is_success(),
        "unexpected status {status}"
    );

    // And the API is unharmed by the dashboard being absent.
    let (status, ctype, _) = get(&app, "/_cluster/health", CLIENT).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.contains("json"));
}
