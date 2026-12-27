//! Orchestration: load both engines, run the suite, time it, collect results.

use anyhow::{Context, Result};
use serde_json::Value;
use std::sync::Arc;
use std::time::Instant;

use crate::compare::{compare, Latency, Outcome};
use crate::corpus::Doc;
use crate::engines::{LoadStats, OpenSearch, Searcher, Wagon};
use crate::env::Environment;
use crate::metrics::{percentile, sorted_sample};
use crate::suite::{self, Case, Probes};
use crate::thresholds::Thresholds;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The 60-document demo corpus. Fast enough for CI; too small to say
    /// anything about performance.
    Quick,
    /// The synthetic corpus. The real benchmark.
    Full,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Quick => "quick",
            Mode::Full => "full",
        }
    }
}

pub struct Plan {
    pub mode: Mode,
    pub index: String,
    pub seed: u64,
    pub reps: usize,
    pub warmup: usize,
    pub concurrency: usize,
    pub bulk_batch: usize,
    pub counter_ops: usize,
    pub thresholds: Thresholds,
}

/// The container `scripts/parity/docker-compose.yml` gives OpenSearch.
///
/// Named here rather than discovered, because the compose file fixes it: a
/// lookup that guessed wrong would report another OpenSearch on the machine.
const OPENSEARCH_CONTAINER: &str = "wagon-parity-opensearch";

pub struct RunResult {
    pub plan_mode: Mode,
    /// Whether OpenSearch was allowed to answer repeated queries from its
    /// request cache. Recorded because a reader cannot interpret an
    /// aggregation latency without it: with the cache on, OpenSearch computes
    /// the first of two hundred identical requests and looks up the rest.
    pub opensearch_request_cache: bool,
    pub docs: usize,
    pub seed: u64,
    pub reps: usize,
    pub warmup: usize,
    pub concurrency: usize,
    pub env: Environment,
    pub wagon_load: LoadStats,
    pub os_load: LoadStats,
    /// What each engine was holding once the corpus was in and merges had
    /// settled. The shapes differ -- Wagon holds document sources in RAM, so its
    /// footprint tracks the corpus, while OpenSearch pre-allocates a heap that
    /// barely moves -- and which is cheaper therefore depends on the document
    /// count, which is why both are recorded against it.
    pub wagon_memory: crate::memory::Footprint,
    pub os_memory: crate::memory::Footprint,
    pub wagon_disk: Option<u64>,
    pub wagon_disk_parts: Option<std::collections::BTreeMap<String, u64>>,
    pub os_disk: Option<u64>,
    pub wagon_schema: Value,
    pub os_index_body: Value,
    pub outcomes: Vec<Outcome>,
    pub skipped: Vec<(String, String)>,
    pub thresholds: Thresholds,
    /// Write-path comparison: a counter bump against a partial update.
    pub counters: Option<CounterResult>,
}

impl RunResult {
    pub fn failures(&self) -> Vec<&Outcome> {
        self.outcomes.iter().filter(|o| !o.passed()).collect()
    }
}

pub struct CounterResult {
    pub ops: usize,
    pub wagon: Latency,
    pub os: Latency,
    pub wagon_total_ms: f64,
    pub os_total_ms: f64,
    /// Index size after the counter work, so the cost of OpenSearch rewriting
    /// each document is visible and not only inferred.
    pub wagon_disk_after: Option<u64>,
    pub os_disk_after: Option<u64>,
}

fn summarise(samples: Vec<f64>) -> Latency {
    let n = samples.len();
    let mean = if n == 0 {
        f64::NAN
    } else {
        samples.iter().sum::<f64>() / n as f64
    };
    let sorted = sorted_sample(samples);
    Latency {
        samples: n,
        p50: percentile(&sorted, 50.0).unwrap_or(f64::NAN),
        p95: percentile(&sorted, 95.0).unwrap_or(f64::NAN),
        p99: percentile(&sorted, 99.0).unwrap_or(f64::NAN),
        min: sorted.first().copied().unwrap_or(f64::NAN),
        max: sorted.last().copied().unwrap_or(f64::NAN),
        mean,
    }
}

/// How many documents the probes and the counter benchmark look at.
///
/// Enough that the term-frequency tables settle; small enough that a billion-
/// document run does not try to hold its corpus. See `Corpus::sample`.
const PROBE_SAMPLE_MAX: usize = 2_000_000;

/// Load both engines and run everything.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    plan: &Plan,
    corpus: &crate::corpus::Corpus,
    wagon_schema: &Value,
    os_index_body: &Value,
    wagon: &Wagon,
    os: &OpenSearch,
    mut env: Environment,
) -> Result<RunResult> {
    eprintln!("-> creating indices");
    wagon.delete_index().await?;
    os.delete_index().await?;
    wagon
        .create_index(wagon_schema)
        .await
        .context("creating the Wagon index")?;
    os.create_index(os_index_body)
        .await
        .context("creating the OpenSearch index")?;

    eprintln!("-> loading {} documents into wagon", corpus.len());
    let wagon_load = wagon.load(corpus.stream(), plan.bulk_batch).await?;
    eprintln!(
        "   {:.0} ms ({:.0} docs/s)",
        wagon_load.total_ms(),
        wagon_load.docs_per_second()
    );
    eprintln!("-> loading {} documents into opensearch", corpus.len());
    // A fresh stream: the same seed gives the same documents in the same order.
    let os_load = os.load(corpus.stream(), plan.bulk_batch).await?;
    eprintln!(
        "   {:.0} ms ({:.0} docs/s)",
        os_load.total_ms(),
        os_load.docs_per_second()
    );

    // Both engines merge segments in the background after a bulk load. Neither
    // is force-merged: a force-merge would flatter whichever engine has the
    // worse merge policy, and no production system force-merges a live index.
    //
    // They are, however, both given the chance to *finish* merging before anything
    // is timed. A merge rewrites postings and term dictionaries, so it competes for
    // CPU and memory bandwidth with the queries being measured, and it is invisible
    // from outside except as latency. The sign of that error is vicious: the faster
    // an engine ingests, the likelier its merge is still running when timing starts,
    // so an ingest *improvement* shows up as a query *regression* — and the two
    // engines here do not ingest at the same speed, so without this wait the
    // comparison is biased against whichever one finished loading first.
    settle(wagon, os).await;

    // Sampled here, after the load and after merges have settled: this is an
    // engine at rest holding the corpus, which is what a machine has to be
    // sized for. The peak during indexing is reported alongside where the
    // platform tracks it, because that is the larger of the two.
    let wagon_memory = match wagon.pid() {
        Some(pid) => crate::memory::process(pid),
        None => crate::memory::Footprint {
            bytes: None,
            peak_bytes: None,
            source: "wagond was not started by this harness".into(),
        },
    };
    let os_memory = crate::memory::container(OPENSEARCH_CONTAINER);
    eprintln!(
        "-> memory: wagon {}, opensearch {}",
        wagon_memory.human(),
        os_memory.human()
    );

    let wagon_disk_loaded = wagon.disk_bytes();

    // Measure disk the way a running deployment actually sits, not the way a
    // freshly-loaded one does. A checkpoint is what lets Wagon retire the log it no
    // longer needs, and a deployment that never snapshots is a misconfigured one --
    // so reporting only the pre-snapshot figure overstates what Wagon costs at rest.
    // Both numbers are reported; OpenSearch's own translog is likewise already
    // trimmed by the flush its refresh performs.
    if let Err(e) = wagon.snapshot().await {
        eprintln!("   could not snapshot before measuring disk: {e}");
    }
    let wagon_disk = wagon.disk_bytes();
    let wagon_disk_parts = wagon.disk_breakdown();
    let os_disk = os.disk_bytes().await.ok();
    if let (Some(a), Some(b)) = (wagon_disk_loaded, wagon_disk) {
        eprintln!(
            "-> disk after load {:.1} MiB, after a checkpoint {:.1} MiB",
            a as f64 / (1024.0 * 1024.0),
            b as f64 / (1024.0 * 1024.0),
        );
    }

    // A bounded sample, not the corpus: see `Corpus::sample`.
    let corpus_sample = corpus.sample(PROBE_SAMPLE_MAX);
    let probes = Probes::from_corpus(&corpus_sample);
    let schema: wagon_core::IndexSchema = serde_json::from_value(wagon_schema.clone())
        .context("parsing the Wagon schema back into IndexSchema")?;
    let (cases, skipped) = suite::build(&schema, &probes);
    eprintln!(
        "-> {} query cases ({} skipped for this schema)",
        cases.len(),
        skipped.len()
    );

    // ------------------------------------------------------- correctness ---

    let mut outcomes = Vec::with_capacity(cases.len());
    for case in &cases {
        let k = wagon
            .search(&case.wagon)
            .await
            .with_context(|| format!("wagon case {}", case.name))?;
        let o = os
            .search(&case.os)
            .await
            .with_context(|| format!("opensearch case {}", case.name))?;
        let outcome = compare(case, &k, &o, &plan.thresholds);
        if !outcome.passed() {
            eprintln!("   FAIL {}: {}", case.name, outcome.failures.join("; "));
        }
        outcomes.push(outcome);
    }

    // ----------------------------------------------------------- latency ---

    eprintln!(
        "-> latency: {} warmup + {} timed repetitions per case per engine, concurrency {}",
        plan.warmup, plan.reps, plan.concurrency
    );
    for (i, case) in cases.iter().enumerate() {
        let (kl, ol) = time_case(wagon, os, case, plan).await?;
        outcomes[i].wagon_latency = Some(kl);
        outcomes[i].os_latency = Some(ol);

        if plan.concurrency > 1 {
            let k = concurrent(wagon.searcher(), &case.wagon, plan.concurrency, plan.reps).await?;
            let o = concurrent(os.searcher(), &case.os, plan.concurrency, plan.reps).await?;
            outcomes[i].wagon_latency_concurrent = Some(summarise(k));
            outcomes[i].os_latency_concurrent = Some(summarise(o));
        }

        if plan.thresholds.max_wagon_p95_ratio > 0.0 {
            let (k, o) = (
                outcomes[i].wagon_latency.as_ref().unwrap().p95,
                outcomes[i].os_latency.as_ref().unwrap().p95,
            );
            if o > 0.0 && k / o > plan.thresholds.max_wagon_p95_ratio {
                outcomes[i].failures.push(format!(
                    "wagon p95 {k:.2} ms is {:.2}x opensearch's {o:.2} ms, over the {:.2}x limit",
                    k / o,
                    plan.thresholds.max_wagon_p95_ratio
                ));
            }
        }
    }

    // -------------------------------------------------------- write path ---

    let counters = if plan.counter_ops > 0 {
        eprintln!(
            "-> write path: {} counter bumps per engine",
            plan.counter_ops
        );
        Some(counter_benchmark(wagon, os, &corpus_sample, plan.counter_ops).await?)
    } else {
        None
    };

    env.finish();
    Ok(RunResult {
        plan_mode: plan.mode,
        opensearch_request_cache: os.request_cache_enabled(),
        docs: corpus.len(),
        seed: plan.seed,
        reps: plan.reps,
        warmup: plan.warmup,
        concurrency: plan.concurrency,
        env,
        wagon_load,
        os_load,
        wagon_memory,
        os_memory,
        wagon_disk,
        wagon_disk_parts,
        os_disk,
        wagon_schema: wagon_schema.clone(),
        os_index_body: os_index_body.clone(),
        outcomes,
        skipped,
        thresholds: plan.thresholds.clone(),
        counters,
    })
}

/// Warm up, then time both engines on one case with a single client.
///
/// The two engines alternate request by request, so any drift in machine load
/// during the run lands on both of them rather than on whichever went second.
async fn time_case(
    wagon: &Wagon,
    os: &OpenSearch,
    case: &Case,
    plan: &Plan,
) -> Result<(Latency, Latency)> {
    for _ in 0..plan.warmup {
        let _ = wagon.search(&case.wagon).await?;
        let _ = os.search(&case.os).await?;
    }

    let mut k = Vec::with_capacity(plan.reps);
    let mut o = Vec::with_capacity(plan.reps);
    for _ in 0..plan.reps {
        k.push(wagon.search(&case.wagon).await?.elapsed_ms);
        o.push(os.search(&case.os).await?.elapsed_ms);
    }
    Ok((summarise(k), summarise(o)))
}

/// Run `total` requests across `concurrency` tasks and collect every latency.
async fn concurrent(
    searcher: Searcher,
    body: &Value,
    concurrency: usize,
    total: usize,
) -> Result<Vec<f64>> {
    let body = Arc::new(body.clone());
    let per_task = total.div_ceil(concurrency);
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..concurrency {
        let searcher = searcher.clone();
        let body = body.clone();
        set.spawn(async move {
            let mut out = Vec::with_capacity(per_task);
            for _ in 0..per_task {
                out.push(searcher.run(&body).await?.elapsed_ms);
            }
            Ok::<Vec<f64>, anyhow::Error>(out)
        });
    }
    let mut all = Vec::with_capacity(total);
    while let Some(joined) = set.join_next().await {
        all.extend(joined??);
    }
    all.truncate(total);
    Ok(all)
}

/// The write-path comparison the README's central claim rests on.
///
/// Both engines are asked to do the same *thing a user wants*: add one to a
/// like count on an existing document. Wagon mutates a counter column in place.
/// OpenSearch has no such operation, so it runs the closest equivalent — a
/// partial update, which is a read, a merge and a reindex of the whole
/// document. That is not an unfair comparison, it is the comparison: these are
/// the two ways the two engines can serve this request.
async fn counter_benchmark(
    wagon: &Wagon,
    os: &OpenSearch,
    docs: &[Doc],
    ops: usize,
) -> Result<CounterResult> {
    let ids: Vec<&str> = docs
        .iter()
        .take(ops)
        .filter_map(|d| d["id"].as_str())
        .collect();

    let mut wagon_samples = Vec::with_capacity(ids.len());
    let wagon_started = Instant::now();
    for id in &ids {
        let t = Instant::now();
        wagon.bump_counter(id, "likes", 1).await?;
        wagon_samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let wagon_total_ms = wagon_started.elapsed().as_secs_f64() * 1000.0;

    let mut os_samples = Vec::with_capacity(ids.len());
    let os_started = Instant::now();
    for id in &ids {
        let t = Instant::now();
        os.increment_field(id, "likes", 1).await?;
        os_samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let os_total_ms = os_started.elapsed().as_secs_f64() * 1000.0;

    wagon.refresh().await?;
    os.refresh().await?;

    Ok(CounterResult {
        ops: ids.len(),
        wagon: summarise(wagon_samples),
        os: summarise(os_samples),
        wagon_total_ms,
        os_total_ms,
        wagon_disk_after: wagon.disk_bytes(),
        os_disk_after: os.disk_bytes().await.ok(),
    })
}

/// Wait until neither engine's segment count has changed for a few seconds.
///
/// A proxy for "background merges are done". Not exact — a merge that happens to
/// produce the same number of segments slips through — but combined with the quiet
/// period it is enough to stop the latency pass from measuring a merge. Gives up
/// after a bounded wait and says so rather than stalling a benchmark run.
async fn settle(wagon: &Wagon, os: &OpenSearch) {
    use std::time::Duration;
    const QUIET: Duration = Duration::from_secs(4);
    const LIMIT: Duration = Duration::from_secs(180);

    let started = Instant::now();
    let mut last = (wagon.segment_count(), os.segment_count().await);
    let mut steady_since = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = (wagon.segment_count(), os.segment_count().await);
        if now != last {
            last = now;
            steady_since = Instant::now();
        }
        if steady_since.elapsed() >= QUIET {
            break;
        }
        if started.elapsed() > LIMIT {
            eprintln!("   still merging after {LIMIT:?}; measuring anyway");
            break;
        }
    }
    let shown = |n: Option<usize>| n.map(|v| v.to_string()).unwrap_or_else(|| "?".into());
    eprintln!(
        "-> merges settled after {:.1}s: wagon {} segment(s), opensearch {} segment(s)",
        started.elapsed().as_secs_f64(),
        shown(last.0),
        shown(last.1),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarise_reports_the_percentiles_of_the_sample() {
        let l = summarise((1..=100).map(|v| v as f64).collect());
        assert_eq!(l.samples, 100);
        assert_eq!(l.p50, 50.0);
        assert_eq!(l.p95, 95.0);
        assert_eq!(l.p99, 99.0);
        assert_eq!(l.min, 1.0);
        assert_eq!(l.max, 100.0);
        assert!((l.mean - 50.5).abs() < 1e-9);
    }

    #[test]
    fn summarise_of_nothing_is_not_a_number_rather_than_a_zero() {
        let l = summarise(Vec::new());
        assert_eq!(l.samples, 0);
        assert!(l.p50.is_nan());
        assert!(l.mean.is_nan());
    }
}
