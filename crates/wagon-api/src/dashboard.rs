//! The Wagon Dashboard: static assets served straight off disk.
//!
//! The dashboard is plain HTML, CSS and ES modules — no build step, no npm, no
//! CDN. It is served by `wagond` itself from a directory (`--dashboard-dir`,
//! `./dashboard` by default) so that an air-gapped machine with the binary and
//! the directory has the whole UI.
//!
//! `rust-embed` is deliberately not used: it is not in `Cargo.lock`, and adding
//! a dependency to put eight text files in a binary is not worth it. The cost
//! is that the directory has to travel with the binary; see `CONTRIBUTING.md`.
//!
//! Mounting happens in [`crate::router`], which wraps [`crate::routes::router`].
//! The API keeps `/v1`, `/healthz`, `/readyz`, `/metrics` and `/openapi.yaml`;
//! the dashboard takes `/` and every other path. A request under an API prefix
//! that matched no API route still gets the JSON error envelope, not HTML, so
//! `GET /v1/nope` answers exactly as it did before the dashboard existed.
//!
//! ## Configuration
//!
//! [`DashboardConfig::from_process`] reads the process's own command line and
//! environment: `--dashboard`/`WAGON_DASHBOARD` and
//! `--dashboard-dir`/`WAGON_DASHBOARD_DIR`. The flags themselves are declared in
//! `wagon-server`'s `Config` so that `wagond --help` documents them and clap
//! validates them. They are read here rather than threaded through `AppState`
//! because `AppState` and `routes::router` belong to the API surface, not to
//! the UI — see `CONTRIBUTING.md` for the seam this leaves.

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use std::path::{Component, PathBuf};
use std::sync::Arc;

/// Where the dashboard's files are, and whether it is served at all.
#[derive(Debug, Clone)]
pub struct DashboardConfig {
    pub enabled: bool,
    pub dir: PathBuf,
}

impl Default for DashboardConfig {
    fn default() -> Self {
        DashboardConfig {
            enabled: true,
            dir: PathBuf::from("./dashboard"),
        }
    }
}

impl DashboardConfig {
    /// Read the settings from this process's command line, falling back to the
    /// environment and then to the defaults. Command line wins, as clap does.
    pub fn from_process() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self::resolve(&args, |k| std::env::var(k).ok())
    }

    /// The resolution itself, with the two inputs injected so it is testable.
    pub fn resolve<F>(args: &[String], env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let default = DashboardConfig::default();

        let enabled = flag(args, "--dashboard")
            .or_else(|| env("WAGON_DASHBOARD"))
            .map(|v| parse_bool(&v))
            .unwrap_or(default.enabled);

        let dir = flag(args, "--dashboard-dir")
            .or_else(|| env("WAGON_DASHBOARD_DIR"))
            .map(PathBuf::from)
            .unwrap_or(default.dir);

        DashboardConfig { enabled, dir }
    }
}

/// `--name value` or `--name=value`. A bare `--dashboard` means `true`, which
/// is what clap's `default_missing_value` gives.
fn flag(args: &[String], name: &str) -> Option<String> {
    let eq = format!("{name}=");
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some(rest) = arg.strip_prefix(&eq) {
            found = Some(rest.to_string());
        } else if arg == name {
            match args.get(i + 1) {
                Some(next) if !next.starts_with("--") => {
                    found = Some(next.clone());
                    i += 1;
                }
                _ => found = Some("true".to_string()),
            }
        }
        i += 1;
    }
    found
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Add the dashboard to a built API router. A no-op when it is switched off,
/// so `/` then keeps the Elasticsearch-compatible banner the API router put
/// there.
///
/// Two things want the root. A browser arriving at `http://host:8080/` wants
/// the dashboard; an Elasticsearch client probing the same URL wants the version
/// banner, which is how it decides what it is talking to and therefore which
/// requests to send. Rather than making one of them lose, the handler reads the
/// `Accept` header the client already sends and answers the question that was
/// actually asked -- HTML to something that asked for HTML, JSON to everything
/// else, which is what a client library sends.
pub fn mount(router: Router, cfg: DashboardConfig) -> Router {
    if !cfg.enabled {
        // Nothing to negotiate with: the banner is the only answer `/` has.
        return router.route(
            "/",
            get(|| async {
                axum::Json(wagon_es::response::root("wagon", env!("CARGO_PKG_VERSION")))
            }),
        );
    }
    let cfg = Arc::new(cfg);
    let root = cfg.clone();
    router
        .route(
            "/",
            get(move |headers: axum::http::HeaderMap| {
                let cfg = root.clone();
                async move {
                    let wants_html = headers
                        .get(axum::http::header::ACCEPT)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|a| a.contains("text/html"));
                    if wants_html {
                        serve(&cfg, "index.html").into_response()
                    } else {
                        axum::Json(wagon_es::response::root("wagon", env!("CARGO_PKG_VERSION")))
                            .into_response()
                    }
                }
            }),
        )
        // The static assets are a fallback rather than a route, so that every
        // real endpoint wins the path first. As a `/{*path}` route this would
        // collide with the Elasticsearch-compatible `/{index}/_doc/{id}`, and
        // more importantly it would mean a typo in an API path returned a web
        // page instead of an error.
        .fallback(move |method: axum::http::Method, uri: axum::http::Uri| {
            let cfg = cfg.clone();
            async move {
                if method != axum::http::Method::GET {
                    return api_not_found();
                }
                // `{*path}` used to capture without the leading slash, and
                // `is_api_path` still reads the first segment that way.
                serve(&cfg, uri.path().trim_start_matches('/'))
            }
        })
}

/// Prefixes the API owns. A path under one of these that reached the dashboard
/// matched no API route, so it is a routing error and deserves the JSON
/// envelope every other API error has.
const API_PREFIXES: [&str; 5] = ["v1", "healthz", "readyz", "metrics", "openapi.yaml"];

fn is_api_path(path: &str) -> bool {
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    let Some(head) = segments.next() else {
        return false;
    };
    if API_PREFIXES.contains(&head) {
        return true;
    }
    // Elasticsearch names every endpoint with a leading underscore -- `_search`,
    // `_bulk`, `_alias` -- precisely so that index names and endpoints can share
    // the same path space. A request with one of those in it was meant for the
    // API, so a misspelt endpoint must come back as a JSON error. Serving the
    // dashboard's HTML instead would leave a client parsing a web page.
    path.split('/').any(|s| s.starts_with('_'))
}

fn serve(cfg: &DashboardConfig, path: &str) -> Response {
    if is_api_path(path) {
        return api_not_found();
    }

    let path = path.trim_start_matches('/');
    let rel = match safe_relative(path) {
        Some(rel) => rel,
        None => {
            return plain(
                StatusCode::BAD_REQUEST,
                "path escapes the dashboard directory",
            )
        }
    };
    let wants_page = rel.extension().is_none_or(|e| e == "html");

    if !cfg.dir.is_dir() {
        return missing_dir(cfg, wants_page);
    }

    let full = cfg.dir.join(&rel);
    match std::fs::read(&full) {
        Ok(bytes) => asset(bytes, content_type(&rel)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing_file(cfg, &rel, wants_page),
        Err(e) => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("reading {}: {e}", full.display()),
        ),
    }
}

/// Reject anything that is not a plain relative path under the directory:
/// no `..`, no absolute paths, no Windows prefixes, no root.
fn safe_relative(path: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(path);
    let mut out = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        out.push("index.html");
    }
    Some(out)
}

fn content_type(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "yaml" | "yml" => "application/yaml",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn asset(bytes: Vec<u8>, mime: &'static str) -> Response {
    // `no-store`, not `no-cache`: the assets are a few tens of kilobytes read
    // off local disk, and the alternative is an operator editing a file and
    // being served the old one because the response carried no validator.
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response()
}

fn plain(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{message}\n"),
    )
        .into_response()
}

/// The API's own 404 envelope, rebuilt here because the engine was never
/// reached. Same shape and same `type` as `routes::not_found`.
fn api_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(crate::error::ErrorBody {
            error: crate::error::ErrorDetail {
                etype: "not_found".into(),
                message: "no such route".into(),
            },
        }),
    )
        .into_response()
}

/// A configured dashboard with no directory behind it. Says what is wrong and
/// how to fix it, rather than leaving an operator staring at a 404.
fn missing_dir(cfg: &DashboardConfig, wants_page: bool) -> Response {
    let dir = cfg.dir.display().to_string();
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "unknown".into());
    if !wants_page {
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("dashboard assets not found: no such directory {dir}"),
        );
    }
    let body = notice_page(
        "Dashboard assets not found",
        &format!(
            "<p><code>wagond</code> is serving the dashboard from \
             <code>{}</code>, and that directory does not exist.</p>\
             <p>Working directory: <code>{}</code></p>",
            escape(&dir),
            escape(&cwd)
        ),
    );
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        Body::from(body),
    )
        .into_response()
}

/// The directory is there but the file is not.
fn missing_file(cfg: &DashboardConfig, rel: &std::path::Path, wants_page: bool) -> Response {
    let full = cfg.dir.join(rel).display().to_string();
    if !wants_page {
        return plain(
            StatusCode::NOT_FOUND,
            &format!("dashboard asset not found: {full}"),
        );
    }
    let body = notice_page(
        "Dashboard asset not found",
        &format!(
            "<p>The dashboard directory <code>{}</code> exists, but it does not \
             contain <code>{}</code>.</p>",
            escape(&cfg.dir.display().to_string()),
            escape(&rel.display().to_string())
        ),
    );
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        Body::from(body),
    )
        .into_response()
}

/// A self-contained page for the two cases above. No assets: the whole point is
/// that assets could not be loaded.
fn notice_page(title: &str, detail: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Wagon — {title}</title>
<style>
  :root {{ color-scheme: light dark; }}
  body {{ font: 15px/1.6 ui-monospace, SFMono-Regular, Menlo, monospace;
         margin: 0; padding: 2.5rem 1.5rem; max-width: 46rem; }}
  h1 {{ font-size: 1.2rem; margin: 0 0 1rem; }}
  code {{ background: rgba(127,127,127,.18); padding: .1em .35em; border-radius: 3px; }}
  pre {{ background: rgba(127,127,127,.12); padding: .9rem; border-radius: 6px;
        overflow-x: auto; }}
  p {{ margin: .6rem 0; }}
  .hint {{ opacity: .75; }}
</style></head>
<body>
<h1>Wagon — {title}</h1>
{detail}
<p>Point the server at the directory, or turn the dashboard off:</p>
<pre>wagond --dashboard-dir /path/to/wagon/dashboard
wagond --dashboard=false</pre>
<p class="hint">Both are also environment variables:
<code>WAGON_DASHBOARD_DIR</code> and <code>WAGON_DASHBOARD</code>.
The API is unaffected and is still served under <code>/v1</code>.</p>
</body></html>
"#
    )
}

fn escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_serve_the_dashboard_directory() {
        let cfg = DashboardConfig::resolve(&[], |_| None);
        assert!(cfg.enabled);
        assert_eq!(cfg.dir, PathBuf::from("./dashboard"));
    }

    #[test]
    fn flags_beat_the_environment() {
        let cfg = DashboardConfig::resolve(&args(["--dashboard-dir", "/srv/ui"].as_ref()), |k| {
            (k == "WAGON_DASHBOARD_DIR").then(|| "/env/ui".to_string())
        });
        assert_eq!(cfg.dir, PathBuf::from("/srv/ui"));
    }

    #[test]
    fn environment_is_used_without_a_flag() {
        let cfg = DashboardConfig::resolve(&[], |k| match k {
            "WAGON_DASHBOARD" => Some("false".into()),
            "WAGON_DASHBOARD_DIR" => Some("/env/ui".into()),
            _ => None,
        });
        assert!(!cfg.enabled);
        assert_eq!(cfg.dir, PathBuf::from("/env/ui"));
    }

    #[test]
    fn the_dashboard_switches_off() {
        for form in [
            args(["--dashboard=false"].as_ref()),
            args(["--dashboard", "false"].as_ref()),
            args(["--dashboard", "0"].as_ref()),
        ] {
            assert!(
                !DashboardConfig::resolve(&form, |_| None).enabled,
                "{form:?}"
            );
        }
        assert!(DashboardConfig::resolve(&args(["--dashboard"].as_ref()), |_| None).enabled);
        assert!(DashboardConfig::resolve(&args(["--dashboard=true"].as_ref()), |_| None).enabled);
    }

    #[test]
    fn a_following_flag_is_not_eaten_as_a_value() {
        let cfg = DashboardConfig::resolve(
            &args(["--dashboard", "--addr", "127.0.0.1:9"].as_ref()),
            |_| None,
        );
        assert!(cfg.enabled);
        assert_eq!(cfg.dir, PathBuf::from("./dashboard"));
    }

    #[test]
    fn traversal_is_refused() {
        assert!(safe_relative("../../etc/passwd").is_none());
        assert!(safe_relative("/etc/passwd").is_none());
        assert!(safe_relative("js/../../secret").is_none());
        assert_eq!(safe_relative("js/app.js"), Some(PathBuf::from("js/app.js")));
        assert_eq!(
            safe_relative("./index.html"),
            Some(PathBuf::from("index.html"))
        );
        assert_eq!(safe_relative(""), Some(PathBuf::from("index.html")));
    }

    #[test]
    fn api_paths_stay_with_the_api() {
        assert!(is_api_path("v1/nope"));
        assert!(is_api_path("healthz"));
        assert!(is_api_path("openapi.yaml"));
        assert!(!is_api_path("js/app.js"));
        assert!(!is_api_path("v1x/thing"));
    }

    #[test]
    fn content_types_cover_the_assets_we_ship() {
        assert_eq!(
            content_type(std::path::Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type(std::path::Path::new("js/app.js")),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type(std::path::Path::new("css/wagon.css")),
            "text/css; charset=utf-8"
        );
    }
}
