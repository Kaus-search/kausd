//! `wagon-parity` — run the differential and benchmark harness.
//!
//! ```text
//! wagon-parity --quick                 # demo corpus, CI-friendly
//! wagon-parity --full --docs 50000     # the real benchmark
//! ```
//!
//! Exits non-zero when any case misses its threshold, so it can be a CI gate.

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use wagon_parity::corpus;
use wagon_parity::engines::{OpenSearch, Wagon};
use wagon_parity::env::Environment;
use wagon_parity::report;
use wagon_parity::run::{self, Mode, Plan};
use wagon_parity::thresholds::Thresholds;

/// The repository root, as known at compile time. Used only for defaults;
/// every path can be overridden on the command line.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[derive(Debug, Parser)]
#[command(
    name = "wagon-parity",
    about = "Differential and benchmark harness: Wagon against OpenSearch",
    long_about = "Loads the same corpus into Wagon and OpenSearch, runs every query shape \
                  both support, and reports result agreement and latency with no \
                  estimated numbers."
)]
struct Cli {
    /// Demo corpus (60 documents), few repetitions. For CI.
    #[arg(long, conflicts_with = "full")]
    quick: bool,

    /// Synthetic corpus, the real benchmark. This is the default.
    #[arg(long)]
    full: bool,

    /// Documents in `--full` mode.
    #[arg(long, default_value_t = 50_000)]
    docs: usize,

    /// Corpus seed. The same seed gives byte-identical documents.
    #[arg(long, default_value_t = 20_251_211)]
    seed: u64,

    /// Timed repetitions per case per engine.
    #[arg(long)]
    reps: Option<usize>,

    /// Warm-up requests per case per engine, not timed.
    #[arg(long)]
    warmup: Option<usize>,

    /// Concurrent clients during the latency pass. 1 means one request in
    /// flight at a time, which is what the figures mean unless you raise it.
    #[arg(long, default_value_t = 1)]
    concurrency: usize,

    /// Single-document counter bumps to time on each engine. 0 skips it.
    #[arg(long)]
    counter_ops: Option<usize>,

    /// Documents per bulk request.
    #[arg(long, default_value_t = 1_000)]
    bulk_batch: usize,

    /// Index name on both engines.
    #[arg(long, default_value = "parity")]
    index: String,

    /// Where to write the report. `-` writes to stdout.
    #[arg(long)]
    out: Option<PathBuf>,

    /// Also dump every raw measurement as JSON.
    #[arg(long)]
    json_out: Option<PathBuf>,

    /// Threshold file. Omitted, the built-in defaults are used.
    #[arg(long)]
    thresholds: Option<PathBuf>,

    /// Measure and report, but always exit 0.
    #[arg(long)]
    no_gate: bool,

    // ------------------------------------------------------------ engines ---
    /// Use an already-running wagond here instead of starting one. On-disk size
    /// cannot be measured in that case and the report will say so.
    #[arg(long)]
    wagon_url: Option<String>,

    /// Path to the wagond binary. Defaults to the release build.
    #[arg(long)]
    wagond_bin: Option<PathBuf>,

    /// Port for the wagond the harness starts.
    #[arg(long, default_value_t = 18080)]
    wagon_port: u16,

    /// Data directory for the wagond the harness starts. Defaults to a scratch
    /// directory under the system temporary directory.
    #[arg(long)]
    wagon_data_dir: Option<PathBuf>,

    /// WAL durability for the wagond the harness starts.
    #[arg(long, default_value = "interval")]
    wagon_wal_sync: String,

    /// Let OpenSearch answer repeated identical queries from its request cache.
    ///
    /// Off by default. OpenSearch caches the response to a `size: 0`
    /// aggregation and replays it until the index changes, so with this on, a
    /// run of two hundred reps computes one and looks up the rest -- which
    /// measures cache retrieval, not aggregating, and does not grow with the
    /// corpus. Wagon has no such cache and computes every time. Turn it on to
    /// measure the other real thing: a repeated dashboard query over an index
    /// that has not changed.
    #[arg(long)]
    opensearch_request_cache: bool,

    /// OpenSearch base URL.
    #[arg(long, default_value = "http://127.0.0.1:9200")]
    opensearch_url: String,

    /// Do not run `docker compose up`; assume OpenSearch is already there.
    #[arg(long)]
    no_manage_opensearch: bool,

    /// `docker compose down -v` when the run finishes.
    #[arg(long)]
    teardown_opensearch: bool,

    /// Compose file for OpenSearch.
    #[arg(long)]
    compose_file: Option<PathBuf>,

    /// Seconds to wait for OpenSearch to report green or yellow.
    #[arg(long, default_value_t = 180)]
    opensearch_timeout_s: u64,

    /// Keep the wagond data directory after the run.
    #[arg(long)]
    keep_data: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = repo_root();

    let mode = if cli.quick { Mode::Quick } else { Mode::Full };
    let reps = cli.reps.unwrap_or(match mode {
        Mode::Quick => 20,
        Mode::Full => 200,
    });
    let warmup = cli.warmup.unwrap_or(match mode {
        Mode::Quick => 3,
        Mode::Full => 20,
    });
    let counter_ops = cli.counter_ops.unwrap_or(match mode {
        Mode::Quick => 20,
        Mode::Full => 1_000,
    });

    let thresholds = match &cli.thresholds {
        Some(p) => Thresholds::load(p)?,
        None => Thresholds::default(),
    };

    // ------------------------------------------------- corpus and schema ---

    let (docs, wagon_schema) = match mode {
        Mode::Quick => {
            let corpus_path = root.join("examples/demo-corpus.json");
            let schema_path = root.join("examples/posts-schema.json");
            let docs: Vec<corpus::Doc> = serde_json::from_str(
                &std::fs::read_to_string(&corpus_path)
                    .with_context(|| format!("reading {}", corpus_path.display()))?,
            )
            .context("parsing the demo corpus")?;
            let mut schema: Value = serde_json::from_str(
                &std::fs::read_to_string(&schema_path)
                    .with_context(|| format!("reading {}", schema_path.display()))?,
            )
            .context("parsing the demo schema")?;
            schema["name"] = Value::String(cli.index.clone());
            (corpus::Corpus::Fixed(docs), schema)
        }
        Mode::Full => {
            let docs = corpus::Corpus::Generated {
                docs: cli.docs,
                seed: cli.seed,
            };
            let schema = serde_json::to_value(corpus::wagon_schema(&cli.index))?;
            (docs, schema)
        }
    };
    let parsed_schema: wagon_core::IndexSchema = serde_json::from_value(wagon_schema.clone())
        .context("the Wagon schema does not parse as an IndexSchema")?;
    let os_index_body = corpus::opensearch_index_body(&parsed_schema);

    let mut env = Environment::capture();

    // ---------------------------------------------------------- bring up ---

    let compose_file = cli
        .compose_file
        .clone()
        .unwrap_or_else(|| root.join("scripts/parity/docker-compose.yml"));

    let os = if cli.no_manage_opensearch {
        eprintln!("-> using the OpenSearch already at {}", cli.opensearch_url);
        OpenSearch::attach(&cli.opensearch_url, &cli.index)?
    } else {
        eprintln!("-> docker compose up: {}", compose_file.display());
        OpenSearch::compose_up(&compose_file, &cli.opensearch_url, &cli.index)?
    }
    .with_request_cache(cli.opensearch_request_cache);
    if cli.opensearch_request_cache {
        eprintln!(
            "-> OpenSearch may answer from its request cache: repeated queries \
             are a lookup, not an aggregation"
        );
    }
    eprintln!("-> waiting for the OpenSearch cluster to report green or yellow");
    let health = os
        .wait_healthy(Duration::from_secs(cli.opensearch_timeout_s))
        .await
        .context(
            "OpenSearch never became healthy. The harness does not fabricate a comparison: \
             rerun with --no-manage-opensearch against a working instance, or fix the \
             container and try again.",
        )?;
    eprintln!("   cluster health: {health}");
    let version = os.version().await?;
    env.opensearch_version = format!(
        "{} {}",
        version["version"]["distribution"].as_str().unwrap_or("?"),
        version["version"]["number"].as_str().unwrap_or("?")
    );
    env.opensearch_lucene_version = version["version"]["lucene_version"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();

    let data_dir = cli.wagon_data_dir.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("wagon-parity-data-{}", std::process::id()))
    });

    let mut wagon = match &cli.wagon_url {
        Some(url) => {
            eprintln!("-> using the wagond already at {url}");
            let mut k = Wagon::attach(url, &cli.index)?;
            k.wait_ready(Duration::from_secs(30)).await?;
            env.wagond_version = Wagon::version(None);
            k
        }
        None => {
            let bin = cli
                .wagond_bin
                .clone()
                .unwrap_or_else(|| default_wagond(&root));
            if !bin.exists() {
                bail!(
                    "no wagond binary at {}. Build it with `cargo build --release --bin wagond`, \
                     or pass --wagond-bin / --wagon-url.",
                    bin.display()
                );
            }
            eprintln!("-> starting {} on port {}", bin.display(), cli.wagon_port);
            env.wagond_version = Wagon::version(Some(&bin));
            let log = std::env::temp_dir().join("wagon-parity-wagond.log");
            Wagon::spawn(
                &bin,
                &data_dir,
                cli.wagon_port,
                &cli.index,
                &cli.wagon_wal_sync,
                &log,
            )
            .await?
        }
    };

    // --------------------------------------------------------------- run ---

    let plan = Plan {
        mode,
        index: cli.index.clone(),
        seed: cli.seed,
        reps,
        warmup,
        concurrency: cli.concurrency.max(1),
        bulk_batch: cli.bulk_batch.max(1),
        counter_ops,
        thresholds,
    };

    let result = run::run(
        &plan,
        &docs,
        &wagon_schema,
        &os_index_body,
        &wagon,
        &os,
        env,
    )
    .await;

    // ------------------------------------------------------------ report ---

    let outcome = match result {
        Ok(r) => r,
        Err(e) => {
            wagon.shutdown();
            return Err(e);
        }
    };

    let reproduce = reproduce_command(&cli, mode, &plan);
    let md = report::markdown(&outcome, &reproduce);
    let out = cli
        .out
        .clone()
        .unwrap_or_else(|| root.join("docs/benchmarks.md"));
    if out.as_os_str() == "-" {
        println!("{md}");
    } else {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out, &md).with_context(|| format!("writing {}", out.display()))?;
        eprintln!("-> wrote {}", out.display());
    }

    if let Some(path) = &cli.json_out {
        let dump = serde_json::json!({
            "mode": outcome.plan_mode.as_str(),
            "docs": outcome.docs,
            "seed": outcome.seed,
            "reps": outcome.reps,
            "warmup": outcome.warmup,
            "concurrency": outcome.concurrency,
            // Without this, an aggregation latency cannot be read: with the
            // cache on, OpenSearch computes one request in two hundred.
            "opensearch_request_cache": outcome.opensearch_request_cache,
            "environment": outcome.env,
            "wagon_disk_bytes": outcome.wagon_disk,
            "opensearch_disk_bytes": outcome.os_disk,
            "wagon_load_ms": outcome.wagon_load.total_ms(),
            "opensearch_load_ms": outcome.os_load.total_ms(),
            "wagon_schema": outcome.wagon_schema,
            "opensearch_index_body": outcome.os_index_body,
            "thresholds": outcome.thresholds,
            "skipped": outcome.skipped,
            "outcomes": outcome.outcomes,
        });
        std::fs::write(path, serde_json::to_string_pretty(&dump)?)?;
        eprintln!("-> wrote {}", path.display());
    }

    let failures = outcome.failures();
    eprintln!(
        "-> {} cases, {} failing the thresholds",
        outcome.outcomes.len(),
        failures.len()
    );
    for f in &failures {
        eprintln!("   FAIL {}: {}", f.name, f.failures.join("; "));
    }

    wagon.shutdown();
    if cli.teardown_opensearch {
        os.compose_down()?;
    }
    if !cli.keep_data && cli.wagon_data_dir.is_none() && cli.wagon_url.is_none() {
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    if !failures.is_empty() && !cli.no_gate {
        std::process::exit(1);
    }
    Ok(())
}

fn default_wagond(root: &Path) -> PathBuf {
    let target = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("target"));
    target.join("release/wagond")
}

fn reproduce_command(cli: &Cli, mode: Mode, plan: &Plan) -> String {
    let mut parts = vec!["cargo run --release -p wagon-parity --".to_string()];
    parts.push(format!("--{}", mode.as_str()));
    if mode == Mode::Full {
        parts.push(format!("--docs {}", cli.docs));
    }
    parts.push(format!("--seed {}", plan.seed));
    parts.push(format!("--reps {}", plan.reps));
    parts.push(format!("--warmup {}", plan.warmup));
    if plan.concurrency > 1 {
        parts.push(format!("--concurrency {}", plan.concurrency));
    }
    if plan.counter_ops > 0 {
        parts.push(format!("--counter-ops {}", plan.counter_ops));
    }
    parts.join(" ")
}
