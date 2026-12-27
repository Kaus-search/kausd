//! `wagon-bench` — Wagon on its own, measured against itself.
//!
//! The parity harness is the honest comparison, but it needs OpenSearch in
//! Docker and takes about seventeen minutes. That is the wrong loop to sit in
//! while optimising: you want to change one thing and know within a minute
//! whether it helped.
//!
//! This binary loads the same seeded corpus and runs the same query shapes as
//! `wagon-parity`, against Wagon alone. It reports per-case p50 and p95 and, given
//! `--baseline`, the ratio against an earlier run — so a change that makes one
//! shape faster and another slower cannot hide behind an average.
//!
//! It says nothing about OpenSearch. Only `wagon-parity` does that.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use wagon_parity::corpus;
use wagon_parity::engines::Wagon;
use wagon_parity::metrics::{percentile, sorted_sample};
use wagon_parity::suite::{self, Probes};

#[derive(Debug, Parser)]
#[command(
    name = "wagon-bench",
    about = "Wagon-only latency benchmark: the fast loop for optimisation work"
)]
struct Cli {
    /// Documents in the corpus.
    #[arg(long, default_value_t = 50_000)]
    docs: usize,

    /// Corpus seed. The same seed gives byte-identical documents.
    #[arg(long, default_value_t = 20_251_211)]
    seed: u64,

    /// Timed repetitions per case.
    #[arg(long, default_value_t = 200)]
    reps: usize,

    /// Warm-up requests per case, not timed.
    #[arg(long, default_value_t = 20)]
    warmup: usize,

    /// Path to the wagond binary.
    #[arg(long)]
    wagond_bin: PathBuf,

    /// Port for the wagond this starts.
    #[arg(long, default_value_t = 18099)]
    port: u16,

    /// Documents per bulk request.
    #[arg(long, default_value_t = 1_000)]
    bulk_batch: usize,

    /// Write every measurement here as JSON.
    #[arg(long)]
    json_out: Option<PathBuf>,

    /// An earlier `--json-out` to compare against.
    #[arg(long)]
    baseline: Option<PathBuf>,

    /// Single-document counter bumps to time. 0 skips it.
    #[arg(long, default_value_t = 1_000)]
    counter_ops: usize,

    /// Only run cases whose name contains this. For profiling one shape.
    #[arg(long)]
    only: Option<String>,

    /// After loading, print the wagond pid and wait this many seconds before
    /// timing, so a profiler can attach.
    #[arg(long, default_value_t = 0)]
    attach_secs: u64,

    /// A second wagond binary to measure against, **interleaved**.
    ///
    /// Comparing two separate runs on a laptop is not sound: running the same
    /// binary twice on this machine produced a median p95 ratio of 2.2, because
    /// whatever else the machine is doing changes between runs. With this flag
    /// both binaries are loaded with the same corpus and then answer the same
    /// case alternately, request by request, so a noisy second hits both.
    #[arg(long)]
    compare_bin: Option<PathBuf>,

    /// Port for the comparison wagond.
    #[arg(long, default_value_t = 18098)]
    compare_port: u16,

    /// Print each case's Wagon request body and exit, so a shape can be replayed
    /// by hand outside the harness.
    #[arg(long)]
    print_cases: bool,
}

/// Number of Tantivy segments in a Wagon index directory.
///
/// Segment count is a confound in any A/B: a query pays per-segment overhead, so
/// two engines holding the same documents in a different number of segments are
/// not comparable however carefully the requests are timed. Tantivy names every
/// file of a segment `<uuid>.<ext>`, so counting distinct stems counts segments.
fn segment_count(data_dir: &std::path::Path) -> Option<usize> {
    let mut stems = std::collections::BTreeSet::new();
    for index in std::fs::read_dir(data_dir.join("indices")).ok()?.flatten() {
        let dir = index.path().join("index");
        for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            if let Some((stem, ext)) = name.rsplit_once('.') {
                // `.managed.json` and `meta.json` are index-level, not segment files.
                if stem.len() == 32 && ext != "json" {
                    stems.insert(stem.to_string());
                }
            }
        }
    }
    Some(stems.len())
}

/// Block until the index stops changing shape.
///
/// Tantivy merges segments on background threads after a commit. A merge rewrites
/// postings and term dictionaries, so it competes for CPU and memory bandwidth with
/// anything querying at the same time — and it is invisible from outside except as
/// latency. That makes it a trap for a benchmark: the faster an engine ingests, the
/// more likely its merge is still running when timing starts, so an ingest
/// *improvement* shows up as a query *regression*. One change in this repo appeared
/// to make scored queries four times slower for exactly that reason, and was not a
/// regression at all.
///
/// Waiting for the segment count to hold steady is a proxy for "merges are done".
/// It is not exact — a merge that produces the same count would slip through — but
/// combined with the quiet period it is enough to keep the measurement honest.
async fn wait_until_settled(data_dir: &std::path::Path, label: &str) {
    const QUIET: Duration = Duration::from_secs(3);
    const LIMIT: Duration = Duration::from_secs(120);
    let started = Instant::now();
    let mut last = segment_count(data_dir);
    let mut steady_since = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let now = segment_count(data_dir);
        if now != last {
            last = now;
            steady_since = Instant::now();
        }
        if steady_since.elapsed() >= QUIET {
            eprintln!(
                "    {label} settled at {} segments after {:.1}s",
                last.map(|n| n.to_string()).unwrap_or_else(|| "?".into()),
                started.elapsed().as_secs_f64()
            );
            return;
        }
        if started.elapsed() > LIMIT {
            eprintln!("    {label} still merging after {LIMIT:?}; timing anyway");
            return;
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CaseTiming {
    name: String,
    shape: String,
    total: u64,
    p50_ms: f64,
    p95_ms: f64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct BenchRun {
    docs: usize,
    seed: u64,
    reps: usize,
    index_docs_per_s: f64,
    counter_ops_per_s: Option<f64>,
    disk_bytes: Option<u64>,
    #[serde(default)]
    disk_parts: BTreeMap<String, u64>,
    #[serde(default)]
    segments: Option<usize>,
    cases: Vec<CaseTiming>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    eprintln!("==> generating {} documents (seed {})", cli.docs, cli.seed);
    let docs = corpus::generate(cli.docs, cli.seed);
    let schema = corpus::wagon_schema("bench");
    let probes = Probes::from_corpus(&docs);
    let (mut cases, _skipped) = suite::build(&schema, &probes);
    if let Some(filter) = &cli.only {
        cases.retain(|c| c.name.contains(filter.as_str()));
        anyhow::ensure!(!cases.is_empty(), "no case matches --only {filter}");
    }

    if cli.print_cases {
        for case in &cases {
            println!("{}\t{}", case.name, serde_json::to_string(&case.wagon)?);
        }
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let data_dir = dir.path().join("data");
    let log = dir.path().join("wagond.log");

    eprintln!("==> starting wagond on port {}", cli.port);
    let mut wagon = Wagon::spawn(
        &cli.wagond_bin,
        &data_dir,
        cli.port,
        "bench",
        "interval",
        &log,
    )
    .await
    .context("starting wagond")?;

    wagon.delete_index().await.ok();
    wagon.create_index(&serde_json::to_value(&schema)?).await?;

    eprintln!("==> loading");
    let load = wagon.load(docs.iter().cloned(), cli.bulk_batch).await?;
    wagon.refresh().await?;
    let index_rate = load.docs_per_second();
    eprintln!("    {index_rate:.0} docs/s");
    wait_until_settled(&data_dir, "primary").await;

    if cli.attach_secs > 0 {
        eprintln!(
            "==> wagond pid {}; attach a profiler now, timing starts in {}s",
            wagon
                .pid()
                .map(|p| p.to_string())
                .unwrap_or_else(|| "?".into()),
            cli.attach_secs
        );
        tokio::time::sleep(std::time::Duration::from_secs(cli.attach_secs)).await;
    }

    // The comparison engine, if one was asked for: same corpus, same schema,
    // started and loaded before any timing begins.
    let mut other = match &cli.compare_bin {
        Some(bin) => {
            eprintln!(
                "==> starting comparison wagond on port {}",
                cli.compare_port
            );
            let other_dir = dir.path().join("data-b");
            let other_log = dir.path().join("wagond-b.log");
            let k = Wagon::spawn(
                bin,
                &other_dir,
                cli.compare_port,
                "bench",
                "interval",
                &other_log,
            )
            .await
            .context("starting the comparison wagond")?;
            k.delete_index().await.ok();
            k.create_index(&serde_json::to_value(&schema)?).await?;
            eprintln!("==> loading the comparison engine");
            let l = k.load(docs.iter().cloned(), cli.bulk_batch).await?;
            k.refresh().await?;
            eprintln!("    {:.0} docs/s", l.docs_per_second());
            wait_until_settled(&other_dir, "comparison").await;
            Some((k, l.docs_per_second()))
        }
        None => None,
    };

    let searcher = wagon.searcher();
    let other_searcher = other.as_ref().map(|(k, _)| k.searcher());
    let mut timings = Vec::new();
    let mut other_timings = Vec::new();

    eprintln!("==> timing {} cases x {} reps", cases.len(), cli.reps);
    for case in &cases {
        for _ in 0..cli.warmup {
            searcher.run(&case.wagon).await?;
            if let Some(o) = &other_searcher {
                o.run(&case.wagon).await?;
            }
        }
        let mut samples = Vec::with_capacity(cli.reps);
        let mut other_samples = Vec::with_capacity(cli.reps);
        let mut total = 0u64;
        let mut other_total = 0u64;
        for i in 0..cli.reps {
            // Alternate which engine goes first, so neither one always pays for
            // warming a shared cache line or catching the tail of the other's work.
            if i % 2 == 0 {
                let hits = searcher.run(&case.wagon).await?;
                samples.push(hits.elapsed_ms);
                total = hits.total;
                if let Some(o) = &other_searcher {
                    let h = o.run(&case.wagon).await?;
                    other_samples.push(h.elapsed_ms);
                    other_total = h.total;
                }
            } else {
                if let Some(o) = &other_searcher {
                    let h = o.run(&case.wagon).await?;
                    other_samples.push(h.elapsed_ms);
                    other_total = h.total;
                }
                let hits = searcher.run(&case.wagon).await?;
                samples.push(hits.elapsed_ms);
                total = hits.total;
            }
        }
        let sorted = sorted_sample(samples);
        timings.push(CaseTiming {
            name: case.name.clone(),
            shape: case.shape.to_string(),
            total,
            p50_ms: percentile(&sorted, 50.0).unwrap_or(f64::NAN),
            p95_ms: percentile(&sorted, 95.0).unwrap_or(f64::NAN),
        });
        if !other_samples.is_empty() {
            let sorted = sorted_sample(other_samples);
            other_timings.push(CaseTiming {
                name: case.name.clone(),
                shape: case.shape.to_string(),
                total: other_total,
                p50_ms: percentile(&sorted, 50.0).unwrap_or(f64::NAN),
                p95_ms: percentile(&sorted, 95.0).unwrap_or(f64::NAN),
            });
        }
    }

    let counter_rate = if cli.counter_ops > 0 {
        let id = docs[0]
            .get("id")
            .and_then(|v| v.as_str())
            .context("the first corpus document has no id")?
            .to_string();
        let started = Instant::now();
        for _ in 0..cli.counter_ops {
            wagon.bump_counter(&id, "likes", 1).await?;
        }
        Some(cli.counter_ops as f64 / started.elapsed().as_secs_f64())
    } else {
        None
    };

    wagon.refresh().await?;
    let disk = wagon.disk_bytes();
    let disk_parts = wagon.disk_breakdown().unwrap_or_default();

    let run = BenchRun {
        docs: cli.docs,
        seed: cli.seed,
        reps: cli.reps,
        index_docs_per_s: index_rate,
        counter_ops_per_s: counter_rate,
        disk_bytes: disk,
        disk_parts,
        segments: segment_count(&data_dir),
        cases: timings,
    };

    if let Some((_, other_index_rate)) = &other {
        let other_run = BenchRun {
            docs: cli.docs,
            seed: cli.seed,
            reps: cli.reps,
            index_docs_per_s: *other_index_rate,
            counter_ops_per_s: None,
            disk_bytes: None,
            disk_parts: BTreeMap::new(),
            segments: segment_count(&dir.path().join("data-b")),
            cases: other_timings,
        };
        let path = dir.path().join("other.json");
        std::fs::write(&path, serde_json::to_string(&other_run)?)?;
        eprintln!("==> comparing against the other binary, measured in the same window");
        report(&run, Some(&path))?;
    } else {
        report(&run, cli.baseline.as_deref())?;
    }

    if let Some(path) = &cli.json_out {
        std::fs::write(path, serde_json::to_string_pretty(&run)?)?;
        eprintln!("wrote {}", path.display());
    }

    if let Some((k, _)) = &mut other {
        k.shutdown();
    }
    wagon.shutdown();
    Ok(())
}

fn report(run: &BenchRun, baseline: Option<&std::path::Path>) -> Result<()> {
    let base: Option<BenchRun> = match baseline {
        Some(p) => {
            let text = std::fs::read_to_string(p)
                .with_context(|| format!("reading baseline {}", p.display()))?;
            Some(serde_json::from_str(&text)?)
        }
        None => None,
    };
    let base_cases: BTreeMap<&str, &CaseTiming> = base
        .as_ref()
        .map(|b| b.cases.iter().map(|c| (c.name.as_str(), c)).collect())
        .unwrap_or_default();

    println!();
    if base.is_some() {
        println!(
            "{:<34} {:>10} {:>10} {:>9}",
            "case", "p50 ms", "p95 ms", "vs base"
        );
    } else {
        println!("{:<34} {:>10} {:>10}", "case", "p50 ms", "p95 ms");
    }

    let mut faster = 0usize;
    let mut slower = 0usize;
    let mut ratios = Vec::new();
    for c in &run.cases {
        match base_cases.get(c.name.as_str()) {
            Some(b) => {
                let ratio = c.p95_ms / b.p95_ms;
                ratios.push(ratio);
                // Changes under 5% are noise on a laptop; do not dress them up
                // as results.
                let mark = if ratio < 0.95 {
                    faster += 1;
                    "faster"
                } else if ratio > 1.05 {
                    slower += 1;
                    "SLOWER"
                } else {
                    "="
                };
                println!(
                    "{:<34} {:>10.3} {:>10.3} {:>8.2}x {}",
                    c.name, c.p50_ms, c.p95_ms, ratio, mark
                );
            }
            None => println!("{:<34} {:>10.3} {:>10.3}", c.name, c.p50_ms, c.p95_ms),
        }
    }

    println!();
    println!("index          {:.0} docs/s", run.index_docs_per_s);
    match (run.segments, base.as_ref().and_then(|b| b.segments)) {
        (Some(a), Some(b)) => println!(
            "segments       {a} (other: {b}){}",
            if a == b {
                ""
            } else {
                "   <-- NOT COMPARABLE: per-segment overhead differs"
            }
        ),
        (Some(a), None) => println!("segments       {a}"),
        _ => {}
    }
    if let Some(r) = run.counter_ops_per_s {
        println!("counter bumps  {r:.0} ops/s");
    }
    if let Some(b) = run.disk_bytes {
        println!("disk           {:.1} MiB", b as f64 / (1024.0 * 1024.0));
        for (part, size) in &run.disk_parts {
            println!("  {part:<12} {:.1} MiB", *size as f64 / (1024.0 * 1024.0));
        }
    }

    if let Some(b) = &base {
        ratios.sort_by(|x, y| x.partial_cmp(y).unwrap());
        let median = percentile(&ratios, 50.0).unwrap_or(f64::NAN);
        println!();
        println!("vs baseline: {faster} faster, {slower} slower, median p95 ratio {median:.3}");
        println!(
            "             index {:.2}x, counters {:.2}x, disk {:.2}x",
            run.index_docs_per_s / b.index_docs_per_s,
            match (run.counter_ops_per_s, b.counter_ops_per_s) {
                (Some(a), Some(c)) => a / c,
                _ => f64::NAN,
            },
            match (run.disk_bytes, b.disk_bytes) {
                (Some(a), Some(c)) => a as f64 / c as f64,
                _ => f64::NAN,
            }
        );
    }
    Ok(())
}
