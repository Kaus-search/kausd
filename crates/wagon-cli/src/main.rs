//! `wagonctl` — index administration and inspection over HTTP.
//!
//! Everything goes through the public API, so anything the CLI can do, a client
//! can do. Output is meant to be read by a person; `--json` prints exactly what
//! the server sent, for piping into `jq`.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use reqwest::{Client, Method, StatusCode};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use wagon_core::search::SearchRequest;
use wagon_core::IndexSchema;

#[derive(Debug, Parser)]
#[command(
    name = "wagonctl",
    version,
    about = "Talk to a wagond server",
    long_about = "Index administration and inspection for wagond. Every subcommand talks to the \
                  HTTP API; --addr or WAGON_ADDR points at the server."
)]
struct Cli {
    /// Server base URL.
    #[arg(
        long,
        global = true,
        env = "WAGON_ADDR",
        default_value = "http://127.0.0.1:8080"
    )]
    addr: String,

    /// Print the server's JSON instead of a human summary.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Index lifecycle.
    Index {
        #[command(subcommand)]
        action: IndexCmd,
    },
    /// Single-document operations.
    Doc {
        #[command(subcommand)]
        action: DocCmd,
    },
    /// Apply a newline-delimited file of write operations.
    Bulk {
        index: String,
        /// File of NDJSON operations, or `-` for stdin.
        file: String,
        #[arg(long)]
        refresh: bool,
    },
    /// Run a search. Body is a file, `-` for stdin, or inline JSON.
    Search {
        index: String,
        #[arg(default_value = "{}")]
        body: String,
    },
    /// Count matching documents.
    Count {
        index: String,
        #[arg(default_value = "{}")]
        body: String,
    },
    /// Inspect the analyzer pipeline.
    Analyze {
        index: String,
        text: String,
        /// Analyze as this field would be.
        #[arg(long)]
        field: Option<String>,
        /// Or name an analyzer directly.
        #[arg(long)]
        analyzer: Option<String>,
    },
    /// Named query templates.
    Query {
        #[command(subcommand)]
        action: QueryCmd,
    },
    /// Liveness and readiness.
    Health,
    /// Take a snapshot now.
    Snapshot,

    /// Translate an OpenSearch or Elasticsearch mapping into a Wagon schema.
    ///
    /// Reads what `GET /<index>/_mapping` returns and writes a schema `wagon index
    /// create` will take, with a report of everything it could not carry across.
    /// Nothing is guessed: a field with no Wagon equivalent is named, not dropped.
    ///
    /// This does not read an OpenSearch *snapshot*. Those hold Lucene codec files
    /// that Tantivy cannot read. Move the documents by reading them from the live
    /// cluster and writing them through `wagon bulk`.
    Migrate {
        #[command(subcommand)]
        cmd: MigrateCmd,
    },
}

#[derive(Debug, Subcommand)]
enum IndexCmd {
    /// Create an index from a schema file (or `-`, or inline JSON).
    Create {
        name: String,
        schema: String,
    },
    /// Schema and stats.
    Get {
        name: String,
    },
    Delete {
        name: String,
    },
    List,
}

#[derive(Debug, Subcommand)]
enum MigrateCmd {
    /// Turn a mapping into a schema and say what will not survive the move.
    Schema {
        /// Mapping JSON: a file path, or `-` for standard input.
        mapping: String,
        /// Name for the Wagon index.
        #[arg(long)]
        name: String,
        /// Field holding the document id. OpenSearch keeps `_id` outside the
        /// mapping, so it cannot be inferred.
        #[arg(long, default_value = "id")]
        id_field: String,
        /// Write the schema here instead of to standard output. The report always
        /// goes to standard error, so it cannot end up inside the schema.
        #[arg(long)]
        out: Option<String>,
        /// Exit non-zero unless every field translated exactly.
        #[arg(long)]
        strict: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DocCmd {
    /// Index a document from a file, `-`, or inline JSON.
    Put {
        index: String,
        document: String,
        /// Commit before returning, so the document is immediately searchable.
        #[arg(long)]
        refresh: bool,
        /// Document-store precondition: 0 requires absence, n requires version n.
        #[arg(long)]
        if_version: Option<u64>,
    },
    /// Document-store read.
    Get { index: String, id: String },
    Delete {
        index: String,
        id: String,
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(Debug, Subcommand)]
enum QueryCmd {
    /// Register a template from a file, `-`, or inline JSON.
    Put {
        name: String,
        template: String,
    },
    /// Run a registered template. Parameters are `key=value`.
    Run {
        name: String,
        #[arg(value_name = "KEY=VALUE")]
        params: Vec<String>,
    },
    /// List registered templates.
    List,
    Delete {
        name: String,
    },
}

fn main() {
    // Before the runtime exists, because it starts threads.
    let old_env = wagon_core::former_name::adopt_old_env();
    if let Some(warning) = wagon_core::former_name::old_env_warning(&old_env) {
        eprintln!("wagonctl: {warning}");
    }
    let cli = Cli::parse();
    let outcome = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|rt| rt.block_on(run(cli)));
    if let Err(e) = outcome {
        eprintln!("wagonctl: {e:#}");
        std::process::exit(1);
    }
}

struct Ctx {
    client: Client,
    base: String,
    json: bool,
}

impl Ctx {
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        self.send_raw(
            method,
            path,
            body.map(|b| b.to_string()),
            "application/json",
        )
        .await
    }

    async fn send_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        content_type: &str,
    ) -> Result<(StatusCode, Value)> {
        let url = format!("{}{}", self.base.trim_end_matches('/'), path);
        let mut req = self.client.request(method, &url);
        if let Some(b) = body {
            req = req.header("content-type", content_type).body(b);
        }
        let res = req
            .send()
            .await
            .with_context(|| format!("talking to {url}"))?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        let value: Value = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        Ok((status, value))
    }

    /// Fail on an error status, rendering the server's error envelope.
    fn check(&self, status: StatusCode, body: &Value) -> Result<()> {
        if status.is_success() {
            return Ok(());
        }
        let detail = &body["error"];
        match (detail["type"].as_str(), detail["message"].as_str()) {
            (Some(t), Some(m)) => bail!("{} ({}): {}", t, status.as_u16(), m),
            _ => bail!("HTTP {}: {}", status.as_u16(), body),
        }
    }

    /// Print raw JSON if asked, and report whether the human branch should run.
    fn raw(&self, body: &Value) -> bool {
        if self.json {
            println!("{}", serde_json::to_string_pretty(body).unwrap_or_default());
        }
        !self.json
    }
}

/// Check a schema locally, so an obvious mistake costs no round trip.
fn validate_schema(name: &str, body: &Value) -> Result<()> {
    let mut probe = body.clone();
    if let Some(obj) = probe.as_object_mut() {
        obj.entry("name".to_string())
            .or_insert_with(|| Value::String(name.to_string()));
    }
    serde_json::from_value::<IndexSchema>(probe).context("not a valid index schema")?;
    Ok(())
}

/// Same for a search body: a malformed query is caught here, with the serde
/// error pointing at the offending field.
fn validate_search(index: &str, body: &Value) -> Result<()> {
    let mut probe = body.clone();
    let obj = probe
        .as_object_mut()
        .context("search body must be a JSON object")?;
    obj.entry("index".to_string())
        .or_insert_with(|| Value::String(index.to_string()));
    serde_json::from_value::<SearchRequest>(probe).context("not a valid search request")?;
    Ok(())
}

/// A file path, `-` for stdin, or inline JSON.
fn read_input(arg: &str) -> Result<String> {
    if arg == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading stdin")?;
        return Ok(buf);
    }
    let trimmed = arg.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(arg.to_string());
    }
    let path = PathBuf::from(arg);
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

fn read_json(arg: &str) -> Result<Value> {
    let text = read_input(arg)?;
    serde_json::from_str(&text).with_context(|| format!("parsing JSON from {arg}"))
}

async fn run(cli: Cli) -> Result<()> {
    let ctx = Ctx {
        client: Client::new(),
        base: cli.addr.clone(),
        json: cli.json,
    };

    match cli.command {
        Command::Index { action } => index_cmd(&ctx, action).await,
        Command::Doc { action } => doc_cmd(&ctx, action).await,
        Command::Bulk {
            index,
            file,
            refresh,
        } => {
            let body = read_input(&file)?;
            let path = format!("/v1/indices/{index}/_bulk?refresh={refresh}");
            let (status, body) = ctx
                .send_raw(Method::POST, &path, Some(body), "application/x-ndjson")
                .await?;
            ctx.check(status, &body)?;
            if ctx.raw(&body) {
                let items = body["items"].as_array().cloned().unwrap_or_default();
                let failed = items
                    .iter()
                    .filter(|i| i["status"].as_u64().unwrap_or(0) >= 400)
                    .count();
                println!(
                    "{} operations, {} failed, {}ms",
                    items.len(),
                    failed,
                    body["took_ms"].as_u64().unwrap_or(0)
                );
                for item in items.iter().filter(|i| i["error"].is_object()) {
                    println!(
                        "  item {}: {} — {}",
                        item["item"].as_u64().unwrap_or(0),
                        item["error"]["type"].as_str().unwrap_or("error"),
                        item["error"]["message"].as_str().unwrap_or("")
                    );
                }
            }
            if body["errors"] == Value::Bool(true) {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Search { index, body } => {
            let req = read_json(&body)?;
            validate_search(&index, &req)?;
            let (status, res) = ctx
                .send(
                    Method::POST,
                    &format!("/v1/indices/{index}/_search"),
                    Some(req),
                )
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                print_hits(&res);
            }
            Ok(())
        }
        Command::Count { index, body } => {
            let req = read_json(&body)?;
            let (status, res) = ctx
                .send(
                    Method::POST,
                    &format!("/v1/indices/{index}/_count"),
                    Some(req),
                )
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!("{}", res["count"].as_u64().unwrap_or(0));
            }
            Ok(())
        }
        Command::Analyze {
            index,
            text,
            field,
            analyzer,
        } => {
            let mut req = serde_json::json!({ "text": text });
            if let Some(f) = field {
                req["field"] = Value::String(f);
            }
            if let Some(a) = analyzer {
                req["analyzer"] = Value::String(a);
            }
            let (status, res) = ctx
                .send(
                    Method::POST,
                    &format!("/v1/indices/{index}/_analyze"),
                    Some(req),
                )
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!("analyzer: {}", res["analyzer"].as_str().unwrap_or("?"));
                for t in res["tokens"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "  {:>3}  {:<24} [{}..{}]",
                        t["position"].as_u64().unwrap_or(0),
                        t["token"].as_str().unwrap_or(""),
                        t["start_offset"].as_u64().unwrap_or(0),
                        t["end_offset"].as_u64().unwrap_or(0),
                    );
                }
            }
            Ok(())
        }
        Command::Query { action } => query_cmd(&ctx, action).await,
        Command::Health => {
            let (live_status, live) = ctx.send(Method::GET, "/healthz", None).await?;
            let (ready_status, ready) = ctx.send(Method::GET, "/readyz", None).await?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "healthz": {"status": live_status.as_u16(), "body": live},
                        "readyz": {"status": ready_status.as_u16(), "body": ready},
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!(
                    "live:  {}",
                    if live_status.is_success() {
                        "ok"
                    } else {
                        "down"
                    }
                );
                println!(
                    "ready: {} ({} indices)",
                    if ready_status.is_success() {
                        "yes"
                    } else {
                        "no"
                    },
                    ready["indices"].as_u64().unwrap_or(0)
                );
            }
            if !ready_status.is_success() {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Migrate { cmd } => {
            let MigrateCmd::Schema {
                mapping,
                name,
                id_field,
                out,
                strict,
            } = cmd;
            let text = if mapping == "-" {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                std::fs::read_to_string(&mapping)?
            };
            let body: serde_json::Value = serde_json::from_str(&text)?;
            let t = wagon_schema::opensearch::translate(&name, &id_field, &body)
                .map_err(|e| anyhow::anyhow!("{e}"))?;

            let schema = serde_json::to_string_pretty(&t.schema)?;
            match &out {
                Some(path) => std::fs::write(path, format!("{schema}\n"))?,
                None => println!("{schema}"),
            }

            // To standard error, so redirecting the schema to a file cannot capture
            // the report, and so a pipeline cannot quietly swallow it.
            for a in &t.approximations {
                eprintln!(
                    "approximate  {}  ({}): {}",
                    a.field, a.source_type, a.reason
                );
            }
            for u in &t.unsupported {
                eprintln!(
                    "DROPPED      {}  ({}): {}",
                    u.field, u.source_type, u.reason
                );
            }
            if t.is_exact() {
                eprintln!("every field translated exactly.");
            } else {
                eprintln!(
                    "{} field(s) dropped, {} approximated. Read the list above before \
                     loading any documents.",
                    t.unsupported.len(),
                    t.approximations.len()
                );
                if strict {
                    anyhow::bail!("mapping did not translate exactly and --strict was given");
                }
            }
            Ok(())
        }

        Command::Snapshot => {
            let (status, res) = ctx.send(Method::POST, "/v1/_snapshot", None).await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!("{}", res["snapshot"].as_str().unwrap_or("?"));
            }
            Ok(())
        }
    }
}

async fn index_cmd(ctx: &Ctx, action: IndexCmd) -> Result<()> {
    match action {
        IndexCmd::Create { name, schema } => {
            let body = read_json(&schema)?;
            validate_schema(&name, &body)?;
            let (status, res) = ctx
                .send(Method::PUT, &format!("/v1/indices/{name}"), Some(body))
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!(
                    "{name}: {}",
                    if res["created"] == Value::Bool(true) {
                        "created"
                    } else {
                        "already exists with this schema"
                    }
                );
            }
            Ok(())
        }
        IndexCmd::Get { name } => {
            let (status, res) = ctx
                .send(Method::GET, &format!("/v1/indices/{name}"), None)
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                let stats = &res["stats"];
                println!(
                    "{name}: {} docs, {} doc-store records, {} with counters",
                    stats["num_docs"].as_u64().unwrap_or(0),
                    stats["num_doc_store_records"].as_u64().unwrap_or(0),
                    stats["num_counter_records"].as_u64().unwrap_or(0),
                );
                println!(
                    "offset: {} applied, {} visible",
                    stats["last_offset"].as_u64().unwrap_or(0),
                    stats["committed_offset"].as_u64().unwrap_or(0),
                );
                println!("fields:");
                for f in res["schema"]["fields"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                {
                    println!(
                        "  {:<24} {:<10}{}",
                        f["name"].as_str().unwrap_or(""),
                        f["type"].as_str().unwrap_or(""),
                        if f["fast"] == Value::Bool(true) {
                            " fast"
                        } else {
                            ""
                        }
                    );
                }
                let counters = res["schema"]["counters"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if !counters.is_empty() {
                    println!("counters:");
                    for c in counters {
                        println!(
                            "  {:<24} {}",
                            c["name"].as_str().unwrap_or(""),
                            c["type"].as_str().unwrap_or("")
                        );
                    }
                }
            }
            Ok(())
        }
        IndexCmd::Delete { name } => {
            let (status, res) = ctx
                .send(Method::DELETE, &format!("/v1/indices/{name}"), None)
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!("{name}: deleted");
            }
            Ok(())
        }
        IndexCmd::List => {
            let (status, res) = ctx.send(Method::GET, "/v1/indices", None).await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                let names = res["indices"].as_array().cloned().unwrap_or_default();
                if names.is_empty() {
                    println!("no indices");
                }
                for n in names {
                    println!("{}", n.as_str().unwrap_or(""));
                }
            }
            Ok(())
        }
    }
}

async fn doc_cmd(ctx: &Ctx, action: DocCmd) -> Result<()> {
    match action {
        DocCmd::Put {
            index,
            document,
            refresh,
            if_version,
        } => {
            let body = read_json(&document)?;
            let mut path = format!("/v1/indices/{index}/_doc?refresh={refresh}");
            if let Some(v) = if_version {
                path.push_str(&format!("&if_version={v}"));
            }
            let (status, res) = ctx.send(Method::POST, &path, Some(body)).await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!(
                    "{}: {} (offset {}{})",
                    res["id"].as_str().unwrap_or("?"),
                    res["result"].as_str().unwrap_or("?"),
                    res["offset"].as_u64().unwrap_or(0),
                    res["version"]
                        .as_u64()
                        .map(|v| format!(", version {v}"))
                        .unwrap_or_default(),
                );
            }
            Ok(())
        }
        DocCmd::Get { index, id } => {
            let (status, res) = ctx
                .send(Method::GET, &format!("/v1/indices/{index}/_doc/{id}"), None)
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!("version {}", res["version"].as_u64().unwrap_or(0));
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res["source"]).unwrap_or_default()
                );
            }
            Ok(())
        }
        DocCmd::Delete { index, id, refresh } => {
            let path = format!("/v1/indices/{index}/_doc/{id}?refresh={refresh}");
            let (status, res) = ctx.send(Method::DELETE, &path, None).await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!(
                    "{id}: deleted (offset {})",
                    res["offset"].as_u64().unwrap_or(0)
                );
            }
            Ok(())
        }
    }
}

async fn query_cmd(ctx: &Ctx, action: QueryCmd) -> Result<()> {
    match action {
        QueryCmd::Put { name, template } => {
            let body = read_json(&template)?;
            let (status, res) = ctx
                .send(Method::PUT, &format!("/v1/q/{name}"), Some(body))
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!("{name}: registered");
            }
            Ok(())
        }
        QueryCmd::Run { name, params } => {
            let mut path = format!("/v1/q/{name}");
            let mut first = true;
            for p in &params {
                let (k, v) = p
                    .split_once('=')
                    .with_context(|| format!("parameter {p:?} must be key=value"))?;
                path.push(if first { '?' } else { '&' });
                first = false;
                path.push_str(&format!("{}={}", urlencode(k), urlencode(v)));
            }
            let (status, res) = ctx.send(Method::GET, &path, None).await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                print_hits(&res);
            }
            Ok(())
        }
        QueryCmd::List => {
            let (status, res) = ctx.send(Method::GET, "/v1/q", None).await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                let qs = res["queries"].as_array().cloned().unwrap_or_default();
                if qs.is_empty() {
                    println!("no named queries");
                }
                for q in qs {
                    println!(
                        "{:<24} {:<16} {}",
                        q["name"].as_str().unwrap_or(""),
                        q["index"].as_str().unwrap_or("-"),
                        q["description"].as_str().unwrap_or("")
                    );
                }
            }
            Ok(())
        }
        QueryCmd::Delete { name } => {
            let (status, res) = ctx
                .send(Method::DELETE, &format!("/v1/q/{name}"), None)
                .await?;
            ctx.check(status, &res)?;
            if ctx.raw(&res) {
                println!("{name}: deleted");
            }
            Ok(())
        }
    }
}

fn print_hits(res: &Value) {
    let hits = res["hits"].as_array().cloned().unwrap_or_default();
    println!(
        "{} hits ({} shown) in {}ms{}",
        res["total"].as_u64().unwrap_or(0),
        hits.len(),
        res["took_ms"].as_u64().unwrap_or(0),
        if res["timed_out"] == Value::Bool(true) {
            "  [timed out: partial results]"
        } else {
            ""
        }
    );
    for (n, hit) in hits.iter().enumerate() {
        println!(
            "{:>3}. {:<24} {:>8.3}  {}",
            n + 1,
            hit["id"].as_str().unwrap_or(""),
            hit["score"].as_f64().unwrap_or(0.0),
            compact(&hit["source"]),
        );
        for inner in hit["inner_hits"].as_array().cloned().unwrap_or_default() {
            println!(
                "       ↳ {:<22} {:>8.3}  {}",
                inner["id"].as_str().unwrap_or(""),
                inner["score"].as_f64().unwrap_or(0.0),
                compact(&inner["source"]),
            );
        }
    }
    if let Some(aggs) = res["aggs"].as_object() {
        for (name, agg) in aggs {
            println!("agg {name}: {}", compact(agg));
        }
    }
    if let Some(cursor) = res["cursor"].as_str() {
        println!("cursor: {cursor}");
    }
}

/// One line, truncated: a source blob should not flood the terminal.
fn compact(v: &Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 96 {
        let cut: String = s.chars().take(93).collect();
        format!("{cut}...")
    } else {
        s
    }
}

/// Minimal percent-encoding for query-string parameters. The CLI has no URL
/// builder dependency and only ever needs this.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    // ---- the helpers the subcommands are built out of -------------------
    //
    // These are pure and were untested: every existing test drove clap or a
    // validator, so the formatting and encoding the user actually sees was
    // only ever exercised by running the binary.

    #[test]
    fn urlencode_leaves_the_unreserved_set_alone_and_escapes_the_rest() {
        // RFC 3986 unreserved: these must survive untouched, or a perfectly
        // ordinary index name comes back percent-mangled.
        let keep = "AZaz09-_.~";
        assert_eq!(urlencode(keep), keep);

        assert_eq!(urlencode("a b"), "a%20b");
        assert_eq!(urlencode("a&b=c"), "a%26b%3Dc");
        assert_eq!(urlencode("a/b?c#d"), "a%2Fb%3Fc%23d");
        assert_eq!(urlencode("+"), "%2B");
        assert_eq!(urlencode("%"), "%25");
    }

    #[test]
    fn urlencode_escapes_every_byte_of_a_multibyte_character() {
        // Telugu is the case this project exists to get right. The encoding is
        // per byte of UTF-8, upper-case hex, and must round-trip.
        let enc = urlencode("ర");
        assert_eq!(enc, "%E0%B0%B0");
        assert!(
            !enc.contains(|c: char| c.is_ascii_lowercase()),
            "hex digits must be upper case: {enc}"
        );
    }

    #[test]
    fn compact_counts_characters_not_bytes() {
        // The truncation is `chars().take(93)`, deliberately: counting bytes
        // would cut a Telugu character in half and produce invalid UTF-8 in
        // the middle of a terminal line.
        let long = Value::String("అ".repeat(200));
        let out = compact(&long);
        assert!(out.ends_with("..."), "expected a truncation, got {out}");
        assert_eq!(out.chars().count(), 96, "93 kept plus the ellipsis");
        // And it is still valid text, not a split character.
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    #[test]
    fn compact_leaves_a_short_value_exactly_as_it_was() {
        let v = serde_json::json!({"a": 1});
        assert_eq!(compact(&v), v.to_string());
        assert!(!compact(&v).ends_with("..."));

        // Exactly at the boundary: 96 characters is short enough to keep.
        let edge = Value::String("x".repeat(94)); // 94 + 2 quotes = 96
        assert_eq!(compact(&edge).chars().count(), 96);
        assert!(!compact(&edge).ends_with("..."));
    }

    #[test]
    fn read_input_tells_inline_json_from_a_path() {
        // Inline, both shapes, and with leading space -- the check trims.
        assert_eq!(read_input(r#"{"a":1}"#).unwrap(), r#"{"a":1}"#);
        assert_eq!(read_input("  [1,2]").unwrap(), "  [1,2]");

        // A path that does not exist is an error naming the path, not a
        // silent fallback to treating the argument as a document.
        let err = read_input("/no/such/file.json").unwrap_err().to_string();
        assert!(err.contains("/no/such/file.json"), "error was: {err}");
    }

    #[test]
    fn read_input_reads_a_real_file() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("body.json");
        std::fs::write(&f, r#"{"query":{"match_all":{}}}"#).unwrap();
        let text = read_input(f.to_str().unwrap()).unwrap();
        assert!(text.contains("match_all"));
    }

    #[test]
    fn read_json_names_the_argument_when_the_json_is_bad() {
        let err = read_json("{not json}").unwrap_err().to_string();
        assert!(
            err.contains("{not json}"),
            "the message should quote what was given: {err}"
        );
    }

    #[test]
    fn validate_schema_fills_in_the_name_from_the_command_line() {
        // The schema body need not repeat the index name; the CLI supplies it.
        // `fields` is a list, not a map -- a map is the mistake people make,
        // and it has to be caught here rather than by the server.
        let body = serde_json::json!({
            "fields": [{"name": "t", "type": "text"}]
        });
        validate_schema("books", &body).expect("a body without a name is fine");

        // A name already present is not overwritten into an error.
        let named = serde_json::json!({
            "name": "books",
            "fields": [{"name": "t", "type": "text"}]
        });
        validate_schema("books", &named).unwrap();

        // And the common mistake is refused locally, before any round trip.
        let as_map = serde_json::json!({"fields": {"t": {"type": "text"}}});
        let err = validate_schema("books", &as_map).unwrap_err().to_string();
        assert!(err.contains("not a valid index schema"), "error was: {err}");
    }

    #[test]
    fn validate_search_rejects_a_body_that_is_not_an_object() {
        let err = validate_search("books", &serde_json::json!([1, 2, 3]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be a JSON object"), "error was: {err}");
    }

    #[test]
    fn check_renders_the_servers_error_envelope_when_there_is_one() {
        let ctx = Ctx {
            client: Client::new(),
            base: "http://127.0.0.1:8080".into(),
            json: false,
        };

        // The shape wagond actually returns.
        let body = serde_json::json!({
            "error": {"type": "index_not_found_exception", "message": "index not found: books"}
        });
        let err = ctx
            .check(StatusCode::NOT_FOUND, &body)
            .unwrap_err()
            .to_string();
        assert!(err.contains("index_not_found_exception"), "{err}");
        assert!(err.contains("404"), "{err}");
        assert!(err.contains("index not found: books"), "{err}");
    }

    #[test]
    fn check_falls_back_to_the_whole_body_when_the_envelope_is_missing() {
        let ctx = Ctx {
            client: Client::new(),
            base: "http://127.0.0.1:8080".into(),
            json: false,
        };

        // A proxy or a load balancer can answer with something that is not the
        // server's envelope at all. That must still surface, not be swallowed.
        let body = serde_json::json!({"oops": true});
        let err = ctx
            .check(StatusCode::BAD_GATEWAY, &body)
            .unwrap_err()
            .to_string();
        assert!(err.contains("502"), "{err}");
        assert!(err.contains("oops"), "{err}");

        // Success is never an error, whatever the body looks like.
        ctx.check(StatusCode::OK, &body).unwrap();
        ctx.check(StatusCode::CREATED, &serde_json::json!(null))
            .unwrap();
    }

    #[test]
    fn raw_decides_whether_the_human_branch_runs() {
        let mk = |json| Ctx {
            client: Client::new(),
            base: "http://127.0.0.1:8080".into(),
            json,
        };
        // --json prints the JSON and suppresses the formatted output.
        assert!(!mk(true).raw(&serde_json::json!({"a": 1})));
        // Without it, nothing is printed here and the caller formats.
        assert!(mk(false).raw(&serde_json::json!({"a": 1})));
    }

    #[test]
    fn print_hits_survives_every_field_being_absent() {
        // Every lookup in print_hits has a default. This asserts they are
        // really all defaulted: a response missing `hits`, `total`, `took_ms`
        // and the rest must print something rather than panic.
        print_hits(&serde_json::json!({}));
        print_hits(&serde_json::json!({"hits": []}));
        print_hits(&serde_json::json!({
            "total": 2, "took_ms": 7, "timed_out": true,
            "hits": [
                {"id": "a", "score": 1.5, "source": {"t": "x"},
                 "inner_hits": [{"id": "a1", "score": 0.5, "source": {}}]},
                {}
            ],
            "aggs": {"byTag": {"buckets": []}},
            "cursor": "abc"
        }));
    }

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn addr_defaults_and_subcommands_parse() {
        let cli = Cli::parse_from(["wagonctl", "index", "list"]);
        assert_eq!(cli.addr, "http://127.0.0.1:8080");
        assert!(matches!(
            cli.command,
            Command::Index {
                action: IndexCmd::List
            }
        ));
    }

    #[test]
    fn query_run_takes_key_value_parameters() {
        let cli = Cli::parse_from(["wagonctl", "query", "run", "feed", "q=hello", "lang=te"]);
        match cli.command {
            Command::Query {
                action: QueryCmd::Run { name, params },
            } => {
                assert_eq!(name, "feed");
                assert_eq!(params, vec!["q=hello", "lang=te"]);
            }
            other => panic!("wrong command: {other:?}"),
        }
    }

    #[test]
    fn a_bad_schema_is_caught_before_the_request() {
        let bad = serde_json::json!({"fields": "not a list"});
        assert!(validate_schema("posts", &bad).is_err());
        let good = serde_json::json!({"fields": [{"name": "t", "type": "text"}]});
        assert!(validate_schema("posts", &good).is_ok());
    }

    #[test]
    fn a_bad_search_body_is_caught_before_the_request() {
        let bad = serde_json::json!({"query": {"type": "no_such_query"}});
        assert!(validate_search("posts", &bad).is_err());
        let good = serde_json::json!({"query": {"type": "match_all"}, "size": 3});
        assert!(validate_search("posts", &good).is_ok());
    }

    #[test]
    fn inline_json_is_accepted_without_a_file() {
        assert_eq!(read_input("{\"a\":1}").unwrap(), "{\"a\":1}");
    }

    #[test]
    fn urlencoding_escapes_what_it_must() {
        assert_eq!(urlencode("hello world"), "hello%20world");
        assert_eq!(urlencode("te"), "te");
        assert_eq!(urlencode("a&b=c"), "a%26b%3Dc");
    }
}
