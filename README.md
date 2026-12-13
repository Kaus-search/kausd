# Kaus

A search engine for the case where **your whole dataset fits on one machine**.

That one assumption lets Kaus drop sharding, shard routing and cluster consensus, and
spend the complexity budget somewhere more useful: counters that update in place, and
ranking you write as an expression instead of a plugin.

> **Status: v0.1, early.** One author, no production users. Read
> [What is not built yet](#what-is-not-built-yet) before you consider this for anything
> that matters. There is no authentication: do not expose it to a network you do not
> control.

```bash
docker compose up    # kausd on :8080, seeded with a demo corpus, dashboard included
```

## Documentation

| | |
|---|---|
| [**docs/queries.md**](docs/queries.md) | **Every query shape, with the OpenSearch equivalent beside it.** 60 pairs, generated from the suite CI runs. |
| [FEATURES.md](FEATURES.md) | The complete inventory, every caveat attached |
| [COMPARISON.md](COMPARISON.md) | The alternatives, and when not to use Kaus |
| [docs/benchmarks.md](docs/benchmarks.md) | Measured against OpenSearch 2.17.1, by a harness that brings both up itself |
| [docs/performance.md](docs/performance.md) | How the hot paths were found — including two measurements that looked like results and were not |
| [docs/architecture.md](docs/architecture.md) | The read path and the write path, in detail |
| [docs/deployment.md](docs/deployment.md) | Helm chart, Kubernetes operator, replication |
| [docs/migrating-from-opensearch.md](docs/migrating-from-opensearch.md) | Mapping translation and the move itself |
| [docs/elasticsearch-compatibility.md](docs/elasticsearch-compatibility.md) | What the compatibility layer takes, and what it refuses by name |
| [docs/dashboard.md](docs/dashboard.md) | The built-in dashboard |
| [docs/verification.md](docs/verification.md) | `scripts/verify.sh`, which exercises every feature here against a real server |
| [docs/faq.md](docs/faq.md) | Short answers |
| [SPEC.md](SPEC.md) | The engine specification, and the source of truth for behaviour |

## Why

Search engines today make you pick a side.

**OpenSearch and Elasticsearch** let you write custom ranking, but you take a cluster
with it: shards, routing, a coordination layer, a JVM to tune, and the operational
weight that follows. And every counter update — a like, a view, a share — rewrites the
whole document through the indexing pipeline.

**Typesense and Meilisearch** are a pleasure to run, and cannot express a feed ranking
that blends recency, engagement counters and per-request personalisation.

**Quickwit** is append-only, so documents cannot be updated at all.

**Vespa** genuinely does all of it. It is also a large system to adopt and operate, and
it is the honest comparison for Kaus — if you need what Vespa does at Vespa's scale,
use Vespa.

Kaus is for the gap in the middle: a ranked feed whose counters change constantly,
multilingual search over the same corpus, and a few key-value collections alongside —
where the data is tens of gigabytes, not tens of terabytes, and where a cluster is
mostly cost.

## What it is for

Four shapes, each with the query that serves it. The OpenSearch equivalent of every
one is in [docs/queries.md](docs/queries.md).

### A ranked feed whose counters move constantly

The case Kaus exists for. A like, a view or a share mutates a column in place; the
next query sees it. No reindex, no read-modify-write through an indexing pipeline.

```bash
# bump a counter — 0.06 ms, and nothing is reindexed
curl -XPOST localhost:8080/v1/indices/posts/_counters \
  -d '{"id":"p1","ops":[{"kind":"incr","name":"likes","by":1}]}'
```

Ranking is an expression, compiled once and evaluated per document over fast fields,
counters and request parameters:

```
score() * saturation(counter("likes"), 50)
       * exp(-0.000000005 * (now() - field("created_at")))
       * (contains(param("followed_ids"), field("author_id")) ? 1.5 : 1.0)
```

Register it under a name and clients just call it — change the ranking, not the binary:

```bash
PUT /v1/q/home_feed              # filters + ranking + collapse + sort
GET /v1/q/home_feed?user_id=42
```

On the same hardware, 1,000 single-document counter bumps: **0.06 ms p50 and 13,354
ops/s**, against 0.40 ms and 2,247 ops/s for an OpenSearch scripted `_update`.

### Faceted search

Counts per distinct value, alongside the hits, in one request. Kaus's `cardinality` is
**exact** rather than approximate — the whole dataset is local, so there is nothing to
estimate.

```json
{"query": {"type": "match_all"},
 "size": 0,
 "aggs": {"by_lang": {"type": "terms", "field": "language", "size": 10}}}
```

### Multilingual text over one corpus

UAX #29 word segmentation, so Indic scripts tokenise at word boundaries rather than
fracturing at vowel signs and viramas — the case that quietly breaks highlighting
elsewhere. Six analyzers; no stemming or synonyms yet.

```json
{"query": {"type": "match", "field": "title", "text": "హలో ప్రపంచం"}}
```

### Key-value collections beside the index

A versioned document store with compare-and-set, read-your-writes, and field-level
updates — so the small mutable records that usually need a second datastore can live
next to the index that queries them.

```bash
curl -XPOST localhost:8080/v1/indices/posts/_doc \
  -d '{"id":"p1","title":"hello world","created_at":1765000000000}'
```

## Quick start

```bash
docker compose up          # kausd on :8080, seeded with a demo corpus
```

Then open <http://localhost:8080/> for the dashboard: a search explorer, a ranking
playground that diffs two expressions and shows how each document moved, and a
counters view that bumps a counter and shows the score change with the index
untouched. It needs no build step and no network. Turn it off with `--dashboard=false`;
the API is unaffected either way.

```bash
# create an index
curl -XPUT localhost:8080/v1/indices/posts -d @examples/posts-schema.json

# index a document
curl -XPOST localhost:8080/v1/indices/posts/_doc \
  -d '{"id":"p1","title":"hello world","created_at":1765000000000}'

# search
curl -XPOST localhost:8080/v1/indices/posts/_search -d '{
  "query": {"type":"match","field":"title","text":"hello"},
  "size": 10
}'
```

### What it looks like

Every screenshot is the dashboard against the 60-document
`examples/demo-corpus.json`, which is multilingual on purpose.

**Counters — the thing Kaus is for.** `p1` scores 5.558 at rank #7, `likes` is bumped
by 100, and the same query scores it 6.611 at rank #1 — with the doc store version,
the indexed document count and the counter row count all unchanged.

![The counters view: a counter bump changes the score with no reindex](docs/images/dashboard-counters.png)

**Ranking playground.** Edit the expression, run again, and the view diffs the two.

![The ranking playground, scoring with an expression over a live counter](docs/images/dashboard-ranking.png)

**Search explorer.** Every example query is the real `kaus_core::query::Query` AST,
built from the index actually loaded, so nothing shown can drift from what the engine
accepts.

![The search explorer, running a query against the demo corpus](docs/images/dashboard-search.png)

**Analyzer.** Tokens, positions and byte offsets — the offsets matter, because in Indic
scripts one token spans several bytes per character.

![The analyzer, showing tokens and byte offsets for Telugu text](docs/images/dashboard-analyzer.png)

![The aggregations view](docs/images/dashboard-aggs.png)

![The overview: health, replay state, per-index stores and request latency](docs/images/dashboard-overview.png)

## Kaus vs OpenSearch, in short

| | Kaus v0.1 | OpenSearch |
|---|---|---|
| **Shape** | one process, one machine, whole dataset | distributed cluster, sharded |
| **Counter updates** | in place, ~0.06 ms, no reindex | scripted update: read, merge, reindex |
| **Query latency** | parity at the median, 57-60/60 within 2x | the baseline |
| **Indexing** | 17k docs/s | 33k docs/s |
| **Memory** | tracks the corpus: ~270 MB fixed plus **196 B per document** | a fixed heap: 1.5 GB as shipped, independent of corpus |
| **Ranking** | compiled expressions over fast fields + live counters | Painless scripts |
| **API** | its own, plus Elasticsearch's on the same port | the Elasticsearch API |
| **High availability** | followers replay a shared Kafka log; promotion is fenced by epoch | native, mature |
| **Auth / TLS / rate limiting** | **none** | native |
| **Aggregations** | terms, range, stats, cardinality, value_count, filter + nested | far richer: date histogram, percentiles, pipelines |
| **Analysis** | 6 analyzers, no stemming or synonyms | stemmers, stop words, synonyms, many languages |
| **Backup** | repositories in OpenSearch's shape, `fs` and `s3`; restore is offline | repositories, online restore |
| **Operational maturity** | v0.1, one author, no production users | years of production use |

**Choose Kaus** when your dataset fits one machine, your ranking depends on numbers
that change far more often than the documents do, and you would rather operate one
binary than a cluster.

**Choose OpenSearch** when you need the operational maturity, your corpus outgrows one
machine, or you need the aggregation and analysis surface that is honestly not here.

## How fast it is

Measured against OpenSearch 2.17.1 on the same machine and the same 50,000-document
corpus, by a harness that brings both engines up itself and refuses to report a
comparison it could not run. Full numbers and method in
[docs/benchmarks.md](docs/benchmarks.md).

| | |
|---|---|
| Median p50 | **parity** — 1.63 ms vs 1.57 ms |
| Shapes Kaus wins at p50 | **31 of 60** |
| Shapes Kaus wins at p95 | **20 of 60** |
| Same documents returned | 21 of 21 filter-only cases, 10 of 10 aggregations exact |
| Counter bump | **0.06 ms p50, 13,354 ops/s** vs 0.40 ms and 2,247 ops/s |

**The median is parity; the tail is not, and the tail is contention-sensitive.** On an
idle machine Kaus's latencies are tight — `match_en` measured p50 0.50 ms, p95 0.54,
p99 0.56. On a machine with other work on it, the same case measured p50 0.88 but p95
2.08: Kaus's p95 reaches 3.2x its own p50, where OpenSearch never exceeds 1.8x.

That gap is not the query path. The parity harness sends one request at a time, so a
p95 spike is a request colliding with background commit and segment-merge work that
competes for the same cores. OpenSearch isolates merges into a throttled pool of their
own; Kaus does not yet, which is why its tail holds when there is CPU headroom and
spreads when there is not. It is the next thing worth fixing, and it is a scheduling
problem rather than a search one.

Where Kaus loses, the report says so by name rather than averaging it away.

## Architecture

Three stores per index in one process — a Tantivy index for text and filters, a
counter store mutated in place, and a versioned document store — fed by an ordered log
that a single writer per index applies. Snapshots capture all three plus the log offset
together, so a booting process restores and replays from exactly the right place.

Followers replay the same log and hold a full copy. Promotion is fenced by an epoch
stamped into the log itself, so a deposed leader's writes are rejected by every node
without anyone having to reach it. [docs/architecture.md](docs/architecture.md) has the
diagrams and the detail; [docs/deployment.md](docs/deployment.md) has the chart and the
operator.

## What it supports

- **Text**: match, multi-match with per-field boosts, phrase, phrase-prefix
  (search-as-you-type), prefix, fuzzy with length-tiered edit distance, regexp and
  wildcard, case-insensitive variants.
- **Unicode**: UAX #29 word segmentation, so Indic scripts tokenise correctly rather
  than fracturing at vowel signs and viramas.
- **Structure**: term, terms, range, exists, boolean with `minimum_should_match`,
  constant-score filters.
- **Ranking**: expression scoring and filtering, rank features
  (`saturation`, `log_feature`, `sigmoid`, `linear`), custom sort keys.
- **Grouping**: collapse by a field, with inner hits.
- **Aggregations**: terms, range, cardinality (**exact**, not approximate), value_count,
  stats, filter.
- **Documents**: upsert, field-level updates, create-if-absent, compare-and-set on a
  version, get/mget, read-your-writes.
- **Replication**: followers replay a shared Kafka/Redpanda log; roles change at
  runtime through `PUT /v1/_cluster/role`, fenced by epoch.
- **Backup**: snapshot repositories in OpenSearch's shape, `fs` and `s3`.

Several of these carry caveats that will surprise you — `fuzzy` does not analyse its
input, date ranges are second-granular while fast-field reads are millisecond-granular,
keyword ranges compare lexicographically, and a cursor is invalidated by the next
commit. [FEATURES.md](FEATURES.md) lists every one of them against the code.

## Known divergence from Elasticsearch-family engines

**BM25 scores will differ.** Kaus computes IDF globally over one full copy; a sharded
engine computes it per shard. Ranking order is close, absolute scores are not. If you
are migrating and you tier results by *absolute* score rather than by rank, that logic
needs re-tuning. This is a design consequence, not a bug, and it is the first thing to
check when comparing against an existing system.

Kaus's own query DSL is not compatible — its AST is externally tagged, so every node
carries a `"type"`. That is deliberate, and it is why Kaus also answers the
Elasticsearch API on the same port: an existing client can be pointed at it unchanged,
and a request Kaus cannot express is refused by name rather than quietly returning the
wrong documents. See
[docs/elasticsearch-compatibility.md](docs/elasticsearch-compatibility.md) for what
that layer takes and what it refuses, and
[docs/migrating-from-opensearch.md](docs/migrating-from-opensearch.md) for the move —
`kausctl migrate schema` translates a mapping and tells you, field by field, what will
not survive the trip.

## What is not built yet

Being specific, because "early" is not useful on its own.

- **Authentication and authorization.** None. There is no concept of a user or a role.
  Do not expose this to a network you do not control.
- **TLS, rate limiting and query cost limits**, each separately from authentication.
  kausd serves plain HTTP, and an expensive-but-valid query is bounded only by its
  deadline.
- **Automatic failover.** Replication works and promotion is safe, but nothing yet
  decides *when* to promote: it is an operator action or an API call, not a controller
  watching a lease.
- **Online restore.** Restoring is an offline act: copy a backup into the index's
  snapshot directory and start the server. An online `_restore` would have to quiesce
  the index, swap its files and reopen it, and getting that wrong costs data rather
  than uptime.
- **Loading an OpenSearch snapshot.** Not possible and not planned — those hold Lucene
  codec files that Tantivy cannot read. Moving an index means translating the mapping
  and bulk-loading from a live cluster.
- **Schema changes.** There is no mapping-update API and no index aliases: a different
  schema for an existing index is a 409, so adding a field means a new index and a
  reindex.

The full list, feature by feature, is in [FEATURES.md](FEATURES.md#not-implemented).

## Build

```bash
cargo build --release --bin kausd
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all
```

## Layout

```
crates/
  kaus-core        shared types and traits — the contract between every crate
  kaus-schema      schema definition, validation, registry
  kaus-analysis    Unicode tokenisers, filters, analyzer registry
  kaus-index       Tantivy wrapper: writer, commit cadence, atomic reader swap
  kaus-counters    in-place counter store
  kaus-docstore    versioned document store
  kaus-expr        the expression language
  kaus-query       query AST to Tantivy queries
  kaus-collect     collectors, collapse, aggregations, cursors
  kaus-ingest      write-ahead log, shared log, and the single writer
  kaus-snapshot    consistent snapshot and restore
  kaus-api         HTTP API and named queries
  kaus-server      the kausd binary
  kaus-cli         kausctl
  kaus-parity      differential + benchmark harness vs OpenSearch, kaus-bench, kaus-queries
operator/          Kubernetes operator (KausCluster CRD)
deploy/helm/kaus/  Helm chart
```

## Contributing

Issues and pull requests are welcome. Every change must pass
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test --all`;
CI also runs the differential suite against a real OpenSearch, a real Kafka broker and
a real S3 server, because the things worth getting right here are the ones that only
break against the real thing.

## Related

[`Kaus-search/kaus`](https://github.com/Kaus-search/kaus) is the companion project: a
search engine built from first principles in Go, with a chapter and a lab for each
piece — inverted index, BM25, Levenshtein automata, FSTs, BKD trees, segments. It is
where the ideas here are explained rather than optimised, and it doubles as an
independent implementation to test shared primitives against.

## Licence

Apache-2.0 — the same licence as OpenSearch. See [LICENSE](LICENSE).
