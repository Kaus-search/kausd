//! The `_cat` endpoints: the cluster as columns a person reads.
//!
//! These are the first thing anyone who has run OpenSearch types, and Wagon
//! had none of them. Everything here is already available as JSON somewhere
//! else; what `_cat` adds is that it fits on a terminal and lines up, which
//! is not a small thing at three in the morning.
//!
//! Each takes `?v` for a header row and `?format=json` for the JSON an
//! operator would otherwise have had to go and find. The column names are
//! OpenSearch's, including the abbreviations, because the point is that
//! muscle memory works.

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;

use super::{blocking, AppState};
use crate::error::ApiResult;

#[derive(Debug, Default, Deserialize)]
pub struct CatParams {
    /// Present at all means yes, as in OpenSearch: `?v`, not `?v=true`.
    #[serde(default)]
    v: Option<String>,
    #[serde(default)]
    format: Option<String>,
}

impl CatParams {
    fn verbose(&self) -> bool {
        self.v.is_some()
    }
    fn json(&self) -> bool {
        self.format.as_deref() == Some("json")
    }
}

/// Lay rows out as OpenSearch does: columns padded to their widest value,
/// one space between, no trailing space.
///
/// Separate from [`table`] so the tests can call the code that actually
/// runs. A test that rebuilt this layout to check it would pass while this
/// was broken, which is the opposite of what it is for.
fn render(headers: &[&str], rows: &[Vec<String>], verbose: bool) -> String {
    let mut width: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < width.len() {
                width[i] = width[i].max(cell.len());
            }
        }
    }
    let mut out = String::new();
    let mut line = |cells: &[String]| {
        let n = cells.len();
        for (i, cell) in cells.iter().enumerate() {
            if i + 1 == n {
                // No padding on the last column: `_cat` output gets piped
                // into `awk` and diffed, and a trailing space turns an
                // equal comparison into an unequal one.
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<w$} ", w = width[i]));
            }
        }
        out.push('\n');
    };
    if verbose {
        line(&headers.iter().map(|h| (*h).to_string()).collect::<Vec<_>>());
    }
    for row in rows {
        line(row);
    }
    out
}

fn table(headers: &[&str], rows: &[Vec<String>], params: &CatParams) -> Response {
    if params.json() {
        let out: Vec<Value> = rows
            .iter()
            .map(|row| {
                let mut o = serde_json::Map::new();
                for (h, cell) in headers.iter().zip(row) {
                    o.insert((*h).to_string(), Value::String(cell.clone()));
                }
                Value::Object(o)
            })
            .collect();
        return axum::Json(out).into_response();
    }
    (
        [("content-type", "text/plain; charset=utf-8")],
        render(headers, rows, params.verbose()),
    )
        .into_response()
}

/// `GET /_cat/health`
pub async fn health(
    State(state): State<AppState>,
    Query(params): Query<CatParams>,
) -> ApiResult<Response> {
    let h = super::es::cluster_health(State(state)).await?.0;
    let cell = |k: &str| h[k].to_string().trim_matches('"').to_string();
    let row = vec![
        format!(
            "{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        ),
        cell("cluster_name"),
        cell("status"),
        cell("number_of_nodes"),
        cell("number_of_data_nodes"),
        cell("active_shards"),
        cell("active_primary_shards"),
        "0".into(),
        "0".into(),
        cell("unassigned_shards"),
        "0".into(),
        format!(
            "{:.1}%",
            h["active_shards_percent_as_number"].as_f64().unwrap_or(0.0)
        ),
    ];
    Ok(table(
        &[
            "epoch",
            "cluster",
            "status",
            "node.total",
            "node.data",
            "shards",
            "pri",
            "relo",
            "init",
            "unassign",
            "pending_tasks",
            "active_shards_percent",
        ],
        &[row],
        &params,
    ))
}

/// `GET /_cat/indices`
pub async fn indices(
    State(state): State<AppState>,
    Query(params): Query<CatParams>,
) -> ApiResult<Response> {
    let engine = state.engine.clone();
    let rows = blocking(move || {
        let mut rows = Vec::new();
        for name in engine.list_indices()? {
            let info = engine.index_info(&name)?;
            let n = info.schema.shards.max(1);
            // Copies beyond the first, which is what OpenSearch calls `rep`.
            // A placement that names one node per shard has none.
            let reps = info
                .schema
                .shard_nodes
                .as_ref()
                .map_or(0, |nodes| nodes.copies_per_shard().saturating_sub(1));
            rows.push(vec![
                name,
                n.to_string(),
                reps.to_string(),
                info.stats.num_docs.to_string(),
                info.stats.last_offset.to_string(),
                info.stats.committed_offset.to_string(),
            ]);
        }
        Ok(rows)
    })
    .await?;
    Ok(table(
        &[
            "index",
            "pri",
            "rep",
            "docs.count",
            "offset.applied",
            "offset.visible",
        ],
        &rows,
        &params,
    ))
}

/// `GET /_cat/shards`
pub async fn shards(
    State(state): State<AppState>,
    Query(params): Query<CatParams>,
) -> ApiResult<Response> {
    let engine = state.engine.clone();
    let me = state.peers.node_id().to_string();
    let census = blocking(move || engine.census()).await?;
    let mut rows = Vec::new();
    for index in &census {
        for (shard, copies) in index.shards.iter().enumerate() {
            for (nth, node) in copies.iter().enumerate() {
                rows.push(vec![
                    index.index.clone(),
                    shard.to_string(),
                    // `p` for the copy that takes writes, `r` for the rest:
                    // the same letters OpenSearch uses, meaning the same
                    // thing.
                    if nth == 0 { "p".into() } else { "r".into() },
                    if *node == me { "here" } else { "peer" }.to_string(),
                    node.clone(),
                ]);
            }
        }
    }
    Ok(table(
        &["index", "shard", "prirep", "where", "node"],
        &rows,
        &params,
    ))
}

/// `GET /_cat/nodes`
pub async fn nodes(
    State(state): State<AppState>,
    Query(params): Query<CatParams>,
) -> ApiResult<Response> {
    let me = state.peers.node_id().to_string();
    let mut rows = vec![vec![me.clone(), "-".into(), "*".into(), "up".into()]];
    // Asked, not remembered, for the same reason health asks: a node
    // recorded as up stays up in the record long after it has gone.
    let probes = state.engine.peer_nodes().into_iter().map(|(node, url)| {
        let peers = state.peers.clone();
        async move {
            let up = peers.reachable(&url).await;
            vec![
                node,
                url,
                "-".to_string(),
                if up { "up" } else { "unreachable" }.to_string(),
            ]
        }
    });
    rows.extend(futures::future::join_all(probes).await);
    Ok(table(&["name", "url", "this", "status"], &rows, &params))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|c| (*c).to_string()).collect()
    }

    #[test]
    fn columns_line_up_under_the_widest_value() {
        let out = render(
            &["index", "pri"],
            &[row(&["posts", "4"]), row(&["a-much-longer-name", "16"])],
            true,
        );
        assert_eq!(
            out,
            "index              pri\n\
             posts              4\n\
             a-much-longer-name 16\n",
            "every value should start in the same column, which is the whole \
             point of this endpoint existing beside the JSON one"
        );
    }

    #[test]
    fn no_header_without_v() {
        assert_eq!(
            render(&["index"], &[row(&["posts"])], false),
            "posts\n",
            "OpenSearch prints no header unless asked"
        );
    }

    #[test]
    fn a_row_has_no_trailing_space() {
        assert_eq!(render(&["a", "b"], &[row(&["x", "y"])], false), "x y\n");
    }

    #[test]
    fn a_header_wider_than_every_value_still_sets_the_column() {
        assert_eq!(
            render(&["docs.count", "n"], &[row(&["7", "1"])], true),
            "docs.count n\n7          1\n"
        );
    }

    #[test]
    fn no_rows_is_an_empty_body_rather_than_a_header_alone() {
        // An operator reading `_cat/indices` on an empty cluster should get
        // nothing back, not a header promising columns with no rows under
        // them -- that reads as a failure rather than as "none".
        assert_eq!(render(&["index"], &[], false), "");
    }
}
