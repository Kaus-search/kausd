//! Talking to the two engines, and bringing them up.
//!
//! Both clients expose the same five operations — create, load, refresh,
//! search, measure — so `run.rs` never branches on which engine it is driving
//! except where the two genuinely differ.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::corpus::Doc;

/// What one search returned, in the shape the comparison needs.
#[derive(Debug, Clone)]
pub struct Hits {
    pub ids: Vec<String>,
    pub scores: Vec<f64>,
    /// Total matching documents as the engine reported it.
    pub total: u64,
    /// The `_source` of each hit, in the same order as `ids`. Only the fields
    /// the request asked for are present.
    pub sources: Vec<Value>,
    /// Aggregation results, engine-native.
    pub aggs: Value,
    /// Wall-clock time of the HTTP call, in milliseconds.
    pub elapsed_ms: f64,
    /// What the engine said it spent, in milliseconds. Wagon reports `took_ms`,
    /// OpenSearch reports `took`; both are integers, so this is only useful as
    /// a sanity check against the wall clock.
    pub engine_took_ms: f64,
}

/// Which engine a [`Searcher`] talks to. The two response shapes differ enough
/// that one parser cannot serve both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Wagon,
    OpenSearch,
}

/// An owned, cheaply cloned handle that issues one search.
///
/// The concurrent latency pass spawns tasks, which must own what they use;
/// `reqwest::Client` is an `Arc` internally, so cloning this is cheap.
#[derive(Debug, Clone)]
pub struct Searcher {
    http: reqwest::Client,
    url: String,
    engine: Engine,
}

impl Searcher {
    pub async fn run(&self, body: &Value) -> Result<Hits> {
        let started = Instant::now();
        let r = self.http.post(&self.url).json(body).send().await?;
        let status = r.status();
        let text = r.text().await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        if !status.is_success() {
            bail!("{:?} search: {status} {text}", self.engine);
        }
        let v: Value = serde_json::from_str(&text).context("search response")?;
        Ok(match self.engine {
            Engine::Wagon => parse_wagon(&v, elapsed_ms),
            Engine::OpenSearch => parse_opensearch(&v, elapsed_ms),
        })
    }
}

fn parse_wagon(v: &Value, elapsed_ms: f64) -> Hits {
    let hits = v["hits"].as_array().cloned().unwrap_or_default();
    Hits {
        ids: hits
            .iter()
            .map(|h| h["id"].as_str().unwrap_or_default().to_string())
            .collect(),
        scores: hits
            .iter()
            .map(|h| h["score"].as_f64().unwrap_or(f64::NAN))
            .collect(),
        sources: hits
            .iter()
            .map(|h| h.get("source").cloned().unwrap_or(Value::Null))
            .collect(),
        total: v["total"].as_u64().unwrap_or(0),
        aggs: v.get("aggs").cloned().unwrap_or(Value::Null),
        elapsed_ms,
        engine_took_ms: v["took_ms"].as_f64().unwrap_or(f64::NAN),
    }
}

fn parse_opensearch(v: &Value, elapsed_ms: f64) -> Hits {
    let hits = v["hits"]["hits"].as_array().cloned().unwrap_or_default();
    Hits {
        ids: hits
            .iter()
            .map(|h| h["_id"].as_str().unwrap_or_default().to_string())
            .collect(),
        scores: hits
            .iter()
            .map(|h| h["_score"].as_f64().unwrap_or(f64::NAN))
            .collect(),
        sources: hits
            .iter()
            .map(|h| h.get("_source").cloned().unwrap_or(Value::Null))
            .collect(),
        total: v["hits"]["total"]["value"].as_u64().unwrap_or(0),
        aggs: v.get("aggregations").cloned().unwrap_or(Value::Null),
        elapsed_ms,
        engine_took_ms: v["took"].as_f64().unwrap_or(f64::NAN),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LoadStats {
    pub docs: usize,
    /// Time to send every document, excluding the final refresh.
    pub index_ms: f64,
    /// Time the final refresh/commit took.
    pub refresh_ms: f64,
}

impl LoadStats {
    pub fn total_ms(&self) -> f64 {
        self.index_ms + self.refresh_ms
    }
    pub fn docs_per_second(&self) -> f64 {
        if self.total_ms() <= 0.0 {
            return f64::NAN;
        }
        self.docs as f64 / (self.total_ms() / 1000.0)
    }
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(32)
        .build()
        .context("building the HTTP client")
}

// -------------------------------------------------------------------- Wagon ---

/// A `wagond` the harness may or may not have started itself.
pub struct Wagon {
    http: reqwest::Client,
    base: String,
    index: String,
    data_dir: Option<PathBuf>,
    child: Option<std::process::Child>,
    log: Option<PathBuf>,
}

impl Wagon {
    pub fn attach(base: &str, index: &str) -> Result<Self> {
        Ok(Wagon {
            http: client()?,
            base: base.trim_end_matches('/').to_string(),
            index: index.to_string(),
            data_dir: None,
            child: None,
            log: None,
        })
    }

    /// Start `wagond` on `port` with a fresh data directory and wait for
    /// `/readyz`.
    pub async fn spawn(
        binary: &Path,
        data_dir: &Path,
        port: u16,
        index: &str,
        wal_sync: &str,
        log: &Path,
    ) -> Result<Self> {
        // Refuse to start on a port something is already answering on: the
        // harness would otherwise benchmark whatever that is.
        if reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/healthz"))
            .timeout(Duration::from_millis(500))
            .send()
            .await
            .is_ok()
        {
            bail!(
                "something is already listening on 127.0.0.1:{port}. Pass --wagon-port to use \
                 another port, or --wagon-url to benchmark the instance that is already there \
                 on purpose."
            );
        }
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("creating {}", data_dir.display()))?;
        let out = std::fs::File::create(log)
            .with_context(|| format!("creating the wagond log at {}", log.display()))?;
        let err = out.try_clone()?;
        let child = std::process::Command::new(binary)
            .arg("--data-dir")
            .arg(data_dir)
            .arg("--addr")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--engine")
            .arg("tantivy")
            // No periodic snapshots: a snapshot landing mid-benchmark would
            // show up as a latency spike that has nothing to do with the query.
            .arg("--snapshot-interval-s")
            .arg("0")
            .arg("--wal-sync")
            .arg(wal_sync)
            .arg("--log-level")
            .arg("warn")
            .stdout(out)
            .stderr(err)
            .spawn()
            .with_context(|| format!("spawning {}", binary.display()))?;

        let mut wagon = Wagon {
            http: client()?,
            base: format!("http://127.0.0.1:{port}"),
            index: index.to_string(),
            data_dir: Some(data_dir.to_path_buf()),
            child: Some(child),
            log: Some(log.to_path_buf()),
        };
        wagon.wait_ready(Duration::from_secs(60)).await?;
        Ok(wagon)
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Take a snapshot of every index, as a long-running deployment's scheduler does.
    ///
    /// Worth doing before measuring disk: a checkpoint is what lets Wagon retire the
    /// write-ahead log it no longer needs, so an index that has only ever been loaded
    /// is carrying log that a running system would already have released.
    pub async fn snapshot(&self) -> Result<()> {
        let url = format!("{}/v1/_snapshot", self.base);
        let r = self
            .http
            .post(&url)
            .json(&serde_json::json!({}))
            .send()
            .await?;
        if !r.status().is_success() {
            anyhow::bail!("snapshot failed: {}", r.status());
        }
        Ok(())
    }

    /// Number of Tantivy segments, counted from the data directory this handle
    /// started `wagond` on. `None` when the harness did not start the process and
    /// so does not know where its files are.
    ///
    /// Tantivy names every file of a segment `<uuid>.<ext>`, so distinct stems
    /// count segments.
    pub fn segment_count(&self) -> Option<usize> {
        let root = self.data_dir.as_deref()?;
        let mut stems = std::collections::BTreeSet::new();
        for index in std::fs::read_dir(root.join("indices")).ok()?.flatten() {
            let dir = index.path().join("index");
            for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                if let Some((stem, ext)) = name.rsplit_once('.') {
                    if stem.len() == 32 && ext != "json" {
                        stems.insert(stem.to_string());
                    }
                }
            }
        }
        Some(stems.len())
    }

    /// Process id of the wagond this handle started, if it started one.
    /// Only useful for attaching a profiler.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    pub async fn wait_ready(&mut self, within: Duration) -> Result<()> {
        let deadline = Instant::now() + within;
        let mut last = String::from("no attempt made");
        while Instant::now() < deadline {
            // Check the child before the socket. A wagond that died because the
            // port was already taken leaves someone else's wagond answering on
            // it, and the harness would cheerfully benchmark that instead —
            // which is exactly the sort of silent wrong answer a benchmark
            // must never give.
            if let Some(child) = &mut self.child {
                if let Ok(Some(status)) = child.try_wait() {
                    bail!(
                        "the wagond the harness started exited with {status} before becoming \
                         ready; its log is at {}",
                        self.log
                            .as_deref()
                            .unwrap_or(Path::new("<no log>"))
                            .display()
                    );
                }
            }
            match self.http.get(format!("{}/readyz", self.base)).send().await {
                Ok(r) if r.status().is_success() => return Ok(()),
                Ok(r) => last = format!("readyz returned {}", r.status()),
                Err(e) => last = e.to_string(),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        bail!("wagond at {} never became ready: {last}", self.base)
    }

    /// `wagond --version`, or the running process's build if the binary is not
    /// local to us.
    pub fn version(binary: Option<&Path>) -> String {
        match binary {
            Some(b) => std::process::Command::new(b)
                .arg("--version")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| "unknown".into()),
            None => "unknown (attached to an already-running wagond)".into(),
        }
    }

    pub async fn delete_index(&self) -> Result<()> {
        let _ = self
            .http
            .delete(format!("{}/v1/indices/{}", self.base, self.index))
            .send()
            .await;
        Ok(())
    }

    pub async fn create_index(&self, schema: &Value) -> Result<()> {
        let r = self
            .http
            .put(format!("{}/v1/indices/{}", self.base, self.index))
            .json(schema)
            .send()
            .await?;
        if !r.status().is_success() {
            bail!("wagon create index: {} {}", r.status(), r.text().await?);
        }
        Ok(())
    }

    /// Load the corpus through `_bulk`, one `{"op":"index","doc":{...}}` per
    /// line, then commit.
    /// Load a corpus, taking it a batch at a time.
    ///
    /// Takes an iterator rather than a slice so the caller can hand over a
    /// corpus it never holds: at the sizes worth measuring, the documents
    /// would not fit in memory beside the engine being measured.
    pub async fn load<I>(&self, docs: I, batch: usize) -> Result<LoadStats>
    where
        I: IntoIterator<Item = Doc>,
    {
        let started = Instant::now();
        let mut docs = docs.into_iter();
        let mut count: usize = 0;
        loop {
            let chunk: Vec<Doc> = docs.by_ref().take(batch).collect();
            if chunk.is_empty() {
                break;
            }
            count += chunk.len();
            let mut body = String::with_capacity(chunk.len() * 400);
            for d in &chunk {
                body.push_str(&serde_json::to_string(&json!({"op": "index", "doc": d}))?);
                body.push('\n');
            }
            let r = self
                .http
                .post(format!("{}/v1/indices/{}/_bulk", self.base, self.index))
                .header("content-type", "application/x-ndjson")
                .body(body)
                .send()
                .await?;
            let status = r.status();
            let text = r.text().await?;
            if !status.is_success() {
                bail!("wagon bulk: {status} {text}");
            }
            let parsed: Value = serde_json::from_str(&text)?;
            if parsed["errors"] == json!(true) {
                let first = parsed["items"]
                    .as_array()
                    .and_then(|a| a.iter().find(|i| i["error"] != Value::Null))
                    .cloned()
                    .unwrap_or(Value::Null);
                bail!("wagon bulk reported item errors, first: {first}");
            }
        }
        let index_ms = started.elapsed().as_secs_f64() * 1000.0;
        let refresh_started = Instant::now();
        self.refresh().await?;
        Ok(LoadStats {
            docs: count,
            index_ms,
            refresh_ms: refresh_started.elapsed().as_secs_f64() * 1000.0,
        })
    }

    pub async fn refresh(&self) -> Result<()> {
        let r = self
            .http
            .post(format!("{}/v1/indices/{}/_refresh", self.base, self.index))
            .send()
            .await?;
        if !r.status().is_success() {
            bail!("wagon refresh: {} {}", r.status(), r.text().await?);
        }
        Ok(())
    }

    pub fn searcher(&self) -> Searcher {
        Searcher {
            http: self.http.clone(),
            url: format!("{}/v1/indices/{}/_search", self.base, self.index),
            engine: Engine::Wagon,
        }
    }

    pub async fn search(&self, body: &Value) -> Result<Hits> {
        self.searcher().run(body).await
    }

    /// One in-place counter bump: the operation Wagon exists for.
    pub async fn bump_counter(&self, id: &str, name: &str, by: i64) -> Result<()> {
        let body = json!({"id": id, "ops": [{"kind": "incr", "name": name, "by": by}]});
        let r = self
            .http
            .post(format!("{}/v1/indices/{}/_counters", self.base, self.index))
            .json(&body)
            .send()
            .await?;
        if !r.status().is_success() {
            bail!("wagon counter: {} {}", r.status(), r.text().await?);
        }
        Ok(())
    }

    /// Bytes on disk under the data directory. Only available when the harness
    /// started `wagond` itself and therefore knows where that directory is.
    pub fn disk_bytes(&self) -> Option<u64> {
        self.data_dir.as_deref().map(dir_size)
    }

    /// The same bytes, split by what holds them.
    ///
    /// Reporting one lump would be misleading in both directions: the Wagon
    /// data directory contains a write-ahead log, and the OpenSearch figure
    /// from `_stats` excludes its translog. The split lets the report compare
    /// inverted index against inverted index and say what it left out.
    ///
    /// Keys are the per-index subdirectory names Wagon uses — `index`, `wal`,
    /// `snapshots` — plus `schemas` for the top-level schema files.
    pub fn disk_breakdown(&self) -> Option<std::collections::BTreeMap<String, u64>> {
        let root = self.data_dir.as_deref()?;
        let mut out: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(root).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "indices" {
                for index in std::fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    for part in std::fs::read_dir(index.path())
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        let key = part.file_name().to_string_lossy().to_string();
                        let size = if part.path().is_dir() {
                            dir_size(&part.path())
                        } else {
                            part.metadata().map(|m| m.len()).unwrap_or(0)
                        };
                        *out.entry(key).or_default() += size;
                    }
                }
            } else if entry.path().is_dir() {
                *out.entry(name).or_default() += dir_size(&entry.path());
            } else {
                *out.entry(name).or_default() += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        Some(out)
    }

    pub fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Wagon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

// -------------------------------------------------------------- OpenSearch ---

pub struct OpenSearch {
    http: reqwest::Client,
    base: String,
    index: String,
    compose_file: Option<PathBuf>,
    /// See [`OpenSearch::with_request_cache`]. Off unless asked for.
    request_cache: bool,
}

impl OpenSearch {
    pub fn attach(base: &str, index: &str) -> Result<Self> {
        Ok(OpenSearch {
            http: client()?,
            base: base.trim_end_matches('/').to_string(),
            index: index.to_string(),
            compose_file: None,
            request_cache: false,
        })
    }

    /// `docker compose up -d` the single-node OpenSearch in
    /// `scripts/parity/docker-compose.yml`.
    pub fn compose_up(compose_file: &Path, base: &str, index: &str) -> Result<Self> {
        let out = std::process::Command::new("docker")
            .arg("compose")
            .arg("-f")
            .arg(compose_file)
            .arg("up")
            .arg("-d")
            .output()
            .context("running `docker compose up -d` — is Docker running?")?;
        if !out.status.success() {
            bail!(
                "docker compose up failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(OpenSearch {
            http: client()?,
            base: base.trim_end_matches('/').to_string(),
            index: index.to_string(),
            compose_file: Some(compose_file.to_path_buf()),
            request_cache: false,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn compose_down(&self) -> Result<()> {
        let Some(file) = &self.compose_file else {
            return Ok(());
        };
        let out = std::process::Command::new("docker")
            .arg("compose")
            .arg("-f")
            .arg(file)
            .arg("down")
            .arg("-v")
            .output()?;
        if !out.status.success() {
            bail!(
                "docker compose down failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    }

    /// Poll `_cluster/health` until it reports green or yellow.
    ///
    /// OpenSearch takes tens of seconds to boot and the time varies with the
    /// machine, so this polls for a status rather than sleeping a fixed
    /// interval and hoping.
    pub async fn wait_healthy(&self, within: Duration) -> Result<String> {
        let deadline = Instant::now() + within;
        let mut last = String::from("no attempt made");
        while Instant::now() < deadline {
            let url = format!(
                "{}/_cluster/health?wait_for_status=yellow&timeout=2s",
                self.base
            );
            match self.http.get(&url).send().await {
                Ok(r) => {
                    let status = r.status();
                    let text = r.text().await.unwrap_or_default();
                    if status.is_success() {
                        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        let s = v["status"].as_str().unwrap_or("");
                        if s == "green" || s == "yellow" {
                            return Ok(s.to_string());
                        }
                        last = format!("cluster health is {s:?}");
                    } else {
                        last = format!("health returned {status}: {text}");
                    }
                }
                Err(e) => last = e.to_string(),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        bail!("OpenSearch at {} never became healthy: {last}", self.base)
    }

    /// `GET /` — distribution, version, Lucene version.
    pub async fn version(&self) -> Result<Value> {
        let r = self.http.get(&self.base).send().await?;
        Ok(r.json().await?)
    }

    pub async fn delete_index(&self) -> Result<()> {
        let _ = self
            .http
            .delete(format!("{}/{}", self.base, self.index))
            .send()
            .await;
        Ok(())
    }

    pub async fn create_index(&self, body: &Value) -> Result<()> {
        let r = self
            .http
            .put(format!("{}/{}", self.base, self.index))
            .json(body)
            .send()
            .await?;
        if !r.status().is_success() {
            bail!(
                "opensearch create index: {} {}",
                r.status(),
                r.text().await?
            );
        }
        Ok(())
    }

    /// Load a corpus, taking it a batch at a time. See [`Wagon::load`].
    pub async fn load<I>(&self, docs: I, batch: usize) -> Result<LoadStats>
    where
        I: IntoIterator<Item = Doc>,
    {
        let started = Instant::now();
        let mut docs = docs.into_iter();
        let mut count: usize = 0;
        loop {
            let chunk: Vec<Doc> = docs.by_ref().take(batch).collect();
            if chunk.is_empty() {
                break;
            }
            count += chunk.len();
            let mut body = String::with_capacity(chunk.len() * 400);
            for d in &chunk {
                let id = d["id"].as_str().unwrap_or_default();
                body.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n"));
                body.push_str(&serde_json::to_string(d)?);
                body.push('\n');
            }
            let r = self
                .http
                .post(format!("{}/{}/_bulk", self.base, self.index))
                .header("content-type", "application/x-ndjson")
                .body(body)
                .send()
                .await?;
            let status = r.status();
            let text = r.text().await?;
            if !status.is_success() {
                bail!("opensearch bulk: {status} {text}");
            }
            let parsed: Value = serde_json::from_str(&text)?;
            if parsed["errors"] == json!(true) {
                let first = parsed["items"]
                    .as_array()
                    .and_then(|a| a.iter().find(|i| i["index"]["error"] != Value::Null))
                    .cloned()
                    .unwrap_or(Value::Null);
                bail!("opensearch bulk reported item errors, first: {first}");
            }
        }
        let index_ms = started.elapsed().as_secs_f64() * 1000.0;
        let refresh_started = Instant::now();
        self.refresh().await?;
        Ok(LoadStats {
            docs: count,
            index_ms,
            refresh_ms: refresh_started.elapsed().as_secs_f64() * 1000.0,
        })
    }

    pub async fn refresh(&self) -> Result<()> {
        let r = self
            .http
            .post(format!("{}/{}/_refresh", self.base, self.index))
            .send()
            .await?;
        if !r.status().is_success() {
            bail!("opensearch refresh: {} {}", r.status(), r.text().await?);
        }
        Ok(())
    }

    pub fn searcher(&self) -> Searcher {
        Searcher {
            http: self.http.clone(),
            url: format!(
                "{}/{}/_search{}",
                self.base,
                self.index,
                if self.request_cache {
                    ""
                } else {
                    "?request_cache=false"
                }
            ),
            engine: Engine::OpenSearch,
        }
    }

    /// Whether OpenSearch may answer from its request cache. See
    /// [`OpenSearch::with_request_cache`].
    pub fn request_cache_enabled(&self) -> bool {
        self.request_cache
    }

    /// Let OpenSearch answer repeated identical queries from its request cache.
    ///
    /// Off by default, and the default is the point. OpenSearch caches the
    /// response to a `size: 0` aggregation request and replays it until the
    /// index changes. A benchmark asks the same query hundreds of times over an
    /// index that never changes, so with the cache on, one request in two
    /// hundred is computed and the rest are a lookup -- the measurement stops
    /// being about aggregating and becomes about cache retrieval, and it stops
    /// depending on the corpus size at all. Wagon has no such cache and computes
    /// every time, so leaving it on compares one engine working against another
    /// engine remembering.
    ///
    /// Turn it on to measure the other thing, which is also real: what a user
    /// sees when they send the same dashboard query again and nothing has been
    /// indexed since.
    pub fn with_request_cache(mut self, yes: bool) -> Self {
        self.request_cache = yes;
        self
    }

    pub async fn search(&self, body: &Value) -> Result<Hits> {
        self.searcher().run(body).await
    }

    /// The closest OpenSearch has to a counter bump: a partial update, which
    /// reads the document, merges the change and reindexes the whole thing.
    pub async fn increment_field(&self, id: &str, field: &str, by: i64) -> Result<()> {
        let body = json!({
            "script": {
                "lang": "painless",
                "source": format!(
                    "ctx._source.{field} = (ctx._source.{field} == null ? 0 : ctx._source.{field}) + params.by"
                ),
                "params": {"by": by}
            }
        });
        let r = self
            .http
            .post(format!("{}/{}/_update/{}", self.base, self.index, id))
            .json(&body)
            .send()
            .await?;
        if !r.status().is_success() {
            bail!("opensearch update: {} {}", r.status(), r.text().await?);
        }
        Ok(())
    }

    /// Primary-shard store size in bytes, from `_stats`.
    /// Number of Lucene segments in the benchmark index, from `_cat/segments`.
    pub async fn segment_count(&self) -> Option<usize> {
        let url = format!("{}/_cat/segments/{}?format=json", self.base, self.index);
        let r = self.http.get(&url).send().await.ok()?;
        if !r.status().is_success() {
            return None;
        }
        let rows: Vec<Value> = r.json().await.ok()?;
        Some(rows.len())
    }

    pub async fn disk_bytes(&self) -> Result<u64> {
        let r = self
            .http
            .get(format!("{}/{}/_stats/store", self.base, self.index))
            .send()
            .await?;
        let v: Value = r.json().await?;
        v["_all"]["primaries"]["store"]["size_in_bytes"]
            .as_u64()
            .ok_or_else(|| anyhow!("no store size in _stats: {v}"))
    }
}
