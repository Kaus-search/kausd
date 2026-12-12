# Kaus

A search engine for the case where **your whole dataset fits on one machine**.

That one assumption lets Kaus drop sharding, shard routing and cluster consensus, and
spend the complexity budget somewhere more useful: counters that update in place, and
ranking you write as an expression instead of a plugin.

> **Status: v0.1, early.** The single-node path is what works. Read
> [What is not built yet](#what-is-not-built-yet) before you consider this for anything
> that matters.

[**FEATURES.md**](FEATURES.md) is the complete inventory, with every caveat attached.
[**COMPARISON.md**](COMPARISON.md) covers the alternatives and when not to use Kaus.
[**docs/faq.md**](docs/faq.md) has the short answers.

---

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

## How it works

Three stores per index in one process — a Tantivy index for text and filters, a
counter store mutated in place, and a versioned document store — fed by an ordered
log that a single writer per index applies. Snapshots capture all three plus the log
offset together, so a booting process restores and replays from exactly the right
place. [Architecture](#architecture) has the diagrams and the detail.

The design extends to replicas that each replay the same shared log and hold a full
copy, which would make them interchangeable and scale-out a matter of adding a copy.
**That part is design, not v0.1**: the shared log does not exist yet, so today Kaus is
single-node. See [What is not built yet](#what-is-not-built-yet).

### Ranking is configuration

Scoring is an expression, compiled once and evaluated per document over fast fields,
counters and request parameters:

```
score() * saturation(counter("likes"), 50)
       * exp(-0.000000005 * (now() - field("created_at")))
       * (contains(param("followed_ids"), field("author_id")) ? 1.5 : 1.0)
```

Change the ranking, not the binary. Register it under a name and clients just call it:

```
PUT /v1/q/home_feed      # template: filters + ranking + collapse + sort
GET /v1/q/home_feed?user_id=42
```

## Architecture

### High level

One process, one machine, three stores per index. Every mutation — a document, a
counter bump, a delete — becomes an event in an ordered log, and **one writer per
index** applies it. Nothing in the engine needs retry-on-conflict, because nothing
else writes.

```mermaid
flowchart TB
    C[clients] -->|HTTP| API[kaus-api<br/>routes · named queries · OpenAPI]
    API -->|writes| WAL[(kaus-ingest<br/>write-ahead log<br/>CRC, segmented)]
    WAL --> W[single writer per index<br/>idempotent on replay]
    W --> IDX[(Tantivy index<br/>postings · fast fields)]
    W --> CNT[(counter store<br/>64 shards, in place)]
    W --> DOC[(doc store<br/>versioned, immediate)]
    API -->|reads| R[kaus-collect<br/>top-k · collapse · aggs]
    R --> IDX
    R --> CNT
    API -->|get/mget| DOC
    SNAP[kaus-snapshot] -.->|captures all three<br/>plus the log offset| IDX
    SNAP -.-> CNT
    SNAP -.-> DOC
    DASH[dashboard] --> API
```

**Why three stores and not one.** Their update costs are incompatible, and merging
them would make every store pay the most expensive one's price:

| Store | Holds | Update cost | Visible |
|---|---|---|---|
| Tantivy index | text, filters, columnar fast fields | rewrite the document | at the next commit (1000 ms default) |
| Counter store | hot numbers, small sets | mutate a slot **in place** | immediately |
| Doc store | versioned JSON records | replace one map entry | immediately |

A like is a counter write: one slot, no reindex, no commit. That is the whole design
in one sentence, and it is why the `_counters` path is ~6x faster than the closest
thing OpenSearch can do (a scripted partial update, which reads, merges and reindexes
the document).

### Low level: the read path

```
POST /v1/indices/posts/_search
   │
   ├─ kaus-api         parse SearchRequest, resolve the index, take ONE reader
   │                   (an Arc bump — the whole request sees one commit, whatever
   │                    the writer does meanwhile)
   │
   ├─ kaus-query       Query AST ──► Tantivy query
   │                   kaus-expr compiles script_score / script_filter / _expr ONCE
   │
   ├─ kaus-collect     per segment, in parallel only if --search-threads > 1:
   │                     drive_segment ──► for each matching doc:
   │                       · sort key   → term ORDINAL (u64), not text
   │                       · tie-break  → id ORDINAL (u64), not text
   │                       · counters   → slot index, allocation-free
   │                       · BoundedTop keeps k, prunes at 2k
   │                   harvest (survivors only):
   │                       · resolve ordinals → text, one pass per column,
   │                         sorted so each dictionary block is read once
   │
   └─ merge across segments ──► SearchResponse
```

The two ideas that make it quick are both about **not doing work per document that
only the results need**. Ordinals are compared as integers during collection and
turned into text only for the page that survives; and that page is resolved column by
column rather than row by row, so the term dictionary is streamed instead of being
randomly seeked. Getting the second one wrong cost 118 ms on a deep page; the full
story, including two measurements that lied, is in
[docs/performance.md](docs/performance.md).

### Low level: the write path

```
POST /v1/indices/posts/_doc            POST /v1/indices/posts/_counters
   │                                      │
   └──────────────┬───────────────────────┘
                  │
            append to WAL          CRC per record, segmented,
                  │                --wal-sync always | interval | never
                  │
            ApplyGate              mutual exclusion with snapshotting, and
                  │                holder of the authoritative log offset
                  │
            single writer          idempotent on replay: re-applying an event
                  │                after a crash cannot double-count
         ┌────────┼────────┐
         ▼        ▼        ▼
     index    counters   docstore
         │
   commit every commit_interval_ms (or forced by ?refresh=true)
         │
   atomic reader swap (arc_swap) — readers never block, never see a half-commit
```

Recovery is the same path with the source rewound: restore the snapshot, seek the
log to the checkpoint it recorded, replay the tail. A torn final record is detected
by its CRC and discarded. `/readyz` stays red until that has finished, so a client
cannot observe a half-recovered node.

## How fast it is

Measured, not estimated — `cargo run -p kaus-parity -- --full` brings OpenSearch up
itself and writes [docs/benchmarks.md](docs/benchmarks.md). 50,000 documents, both
engines given the same corpus and the same queries written twice, both allowed to
finish merging before anything is timed.

**Against OpenSearch 2.17.1, 60 query shapes, four full runs:**

| | |
|---|---|
| Median p95 | **parity** — the four runs' medians were 0.42x, 1.01x, 1.01x, 1.03x |
| Shapes Kaus wins | **28-29 of 60** in three runs, 56 in the fourth |
| Within 2x | **57-60 of 60** |
| Worst case | 1.9x-3.1x depending on the run |
| Slowest shape, absolute | **4.4 ms p99** — every shape far under the 100 ms target |
| Same documents returned | 21 of 21 filter-only cases, 10 of 10 aggregations exact |

Four runs are quoted rather than one because the spread between them is wider than
most of the differences inside any one of them. The 0.42x run had the same corpus,
the same segment counts on both sides and the same load times as the others; it is
the machine, not the engine. Treat the headline as *parity at the median*, and
treat any single-run number — including one you measure yourself — with the same
suspicion.

**Where Kaus wins, and it is the case it was built for** — incrementing a like:

| 1000 single-document counter bumps | Kaus `_counters` | OpenSearch scripted `_update` |
|---|---:|---:|
| p50 | **0.06 ms** | 0.40 ms |
| p99 | **0.11 ms** | 0.92 ms |
| Throughput | **13,354 ops/s** | 2,247 ops/s |

Kaus mutates one slot. OpenSearch has no in-place counter, so it reads the document,
merges and reindexes it. That is not a rigged comparison; it is the comparison,
because those are the two ways the two engines can serve this request.

**Where OpenSearch still wins:** indexing, at roughly 33,000 documents per second
against 17,500 — a gap that is mostly Lucene's indexing being faster than Tantivy's,
and not something a few hours of profiling will close.

**Memory** is the one that decides whether Kaus fits at all, because Kaus holds
every document's source in RAM while OpenSearch keeps its document store on disk
and needs a roughly fixed heap instead — 1.5 GB as the image ships, still working
at a 256 MB heap (700 MB in all), though a 128 MB heap trips the circuit breaker
on an ordinary bulk and 64 MB will not boot.

Kaus's memory tracks the corpus: **196 bytes per document**, plus about 270 MB
fixed. Measured on documents of ~19 fields and ~354 bytes, loaded through the
bulk API and left to settle: 662 MB at 2M, 1,055 MB at 4M — a straight line. So
10M documents is around 2.2 GB and 100M around 20 GB.

Three things got it there. The first two are **worth little apart and five
times together**:

| | memory at 2M documents |
|---|---|
| Sources as `serde_json::Value`, system allocator | 6,974 MB |
| Sources as bytes, system allocator | 6,722 MB |
| Sources as `serde_json::Value`, jemalloc | 6,343 MB |
| **Sources as bytes, jemalloc** | **1,402 MB** |

A parsed `Value` costs about 2.7 KB for a 354-byte document, because its cost
scales with *field count* rather than size — every field name is its own
allocation. Holding the source as bytes and parsing on read costs 652 bytes
instead, a 4.2x saving measured directly on the store
(`cargo run --release -p kaus-docstore --example memcost`). But under the system
allocator that saving is invisible: indexing frees millions of small objects per
batch and the allocator keeps the pages on its free lists, so `vmmap` showed
5.5 GB sitting dirty-then-swapped in `Malloc Small` with nothing using it.
jemalloc with a 1-second decay returns those pages. Alone, each change is worth
4% and 9%; together they are **5.0x**.

The third is compression. These documents are small and alike — every one
repeats the same field names — and zstd alone barely dents a 350-byte payload,
having no room to build a model before the input ends. A dictionary trained on
the first 2,000 bodies gives it that model up front and the same payload falls
to **73 bytes**, near 5x. Bodies written before training are repacked when it
finishes; each record remembers which form it is in, so a write racing with
training is never misread.

That took the store from 652 to 261 bytes a document, and the server from 560
to **240**. Write throughput is unchanged (17,983 docs/s against 17,772), and so
is query latency, measured A/B on the same 4M-document index:

| | uncompressed | dictionary |
|---|---|---|
| term, 10 hits | 26.9 ms | 27.4 ms |
| term, 100 hits | 27.0 ms | 27.0 ms |
| match, 50 hits | 100.3 ms | 100.5 ms |
| terms aggregation | 64.4 ms | 64.5 ms |

Ten hits and a hundred cost the same, which is the clearest evidence that
decompressing a `_source` is not on the critical path.

Compression level is not the lever: at level 15 with a 256 KB dictionary the
body is 63 bytes instead of 73, for a quarter of the throughput. The body is
only 73 of the 261 bytes a document costs. **The rest is the map** — the id, the
hash table's own slack, and one heap allocation per body. Holding bodies in a
slab and keying into it by offset would be the next real saving; an id and a
version alone cost 69 bytes a document, which is the floor.

The fourth is that bodies left the heap. They are the larger half of what the
store holds and the half it almost never looks at — a query reads the sources
of the handful of documents it returns, not of the corpus — and holding one
cost a separate 80-byte allocation for 73 bytes of data. They now live in an
append-only file beside the index, and the record keeps an offset and a length.
That hands the caching decision to the operating system, which is better placed
to make it: the page cache keeps what is read and drops the rest under
pressure, where a heap cannot.

Appends are buffered, because one body is far smaller than a syscall is worth,
and a body not yet written is served from the buffer so a reader cannot tell.
An overwritten or deleted body leaves its bytes behind, so the store tracks how
much of the file is still reachable and rewrites it when half is waste.

That took the server from 240 to **196 bytes a document**. Query latency did not
move, measured A/B on the same 4M index; writes run at 17,601 docs/s against
17,879, about 2% slower.

**The remaining cost is the map, not the data.** An id and a version alone cost
67 bytes a document, which is the floor; the body itself is 73. A slab
allocator for bodies was measured and rejected — it came out at 216 bytes
against 213 for the boxed layout it would have replaced, because jemalloc's
size classes already pack a 73-byte body into 80 and the arena's own slack
cancels the gain.

**Size a Kaus box by document count**, and watch the field count more than the
byte count.

**On disk they are closer than this document used to claim.** For the same 500k
documents the inverted index is 209 MiB on *both*; everything else is each
engine's logging policy. Kaus's write-ahead log was 408 MiB until a checkpoint
released it to 8 MiB, leaving 288 MiB including a retained snapshot; OpenSearch
sat at 606 MiB with 380 MiB of that an unflushed translog. Measure after a
checkpoint on one side and before a flush on the other and you can get almost
any ratio you like, in either direction.

**Read the caveats.** This is one laptop, one process of each engine, 50k documents,
and a machine that was not idle. OpenSearch is a distributed engine being measured on
a workload that does not need distribution — exactly the case Kaus is built for and
exactly where OpenSearch carries machinery it is not paid for here. It says nothing
about either engine at 10x the corpus, under production traffic, or across nodes. The
counter benchmark uses serial single-document requests, the worst case for
OpenSearch; `_bulk` would close much of that gap.

## Kaus vs OpenSearch, in short

| | Kaus v0.1 | OpenSearch |
|---|---|---|
| **Shape** | one process, one machine, whole dataset | distributed cluster, sharded |
| **Counter updates** | in place, ~0.06 ms, no reindex | scripted update: read, merge, reindex |
| **Query latency** | parity at the median, 57-60/60 within 2x | the baseline |
| **Indexing** | 17.5k docs/s | 33k docs/s |
| **Memory** | tracks the corpus: ~270 MB fixed plus **196 B per document** (compressed sources in a file, map in RAM) | a fixed heap: 1.5 GB as shipped, 700 MB at a 256 MB heap, independent of corpus |
| **Disk** | comparable; the index is the same size, the rest is log and snapshot policy | comparable |
| **Ranking** | compiled expressions over fast fields + live counters | Painless scripts |
| **API** | its own, plus Elasticsearch's on the same port (existing clients work unchanged) | the Elasticsearch API |
| **High availability** | **none** — single node, no replication | native, mature |
| **Auth / TLS / rate limiting** | **none** | native |
| **Aggregations** | terms, range, stats, cardinality, value_count, filter + nested | far richer: date histogram, percentiles, pipelines, arbitrary nesting |
| **Analysis** | 6 analyzers, no stemming or synonyms | stemmers, stop words, synonyms, many languages |
| **Backup** | repositories in OpenSearch's shape, `fs` only, restore is offline | repositories, `fs` and `s3`, online restore |
| **Migration in** | mapping translator + bulk load, snapshot import, or point an existing client at it and reindex | — |
| **Operational maturity** | v0.1, one author, no production users | years of production use |

**Choose Kaus** when your dataset fits one machine, your ranking depends on numbers
that change far more often than the documents do, and you would rather operate one
binary than a cluster.

**Choose OpenSearch** when you need high availability today, your corpus outgrows one
machine, or you need the aggregation and analysis surface that is honestly not here.

## Quick start

```bash
docker compose up          # kausd on :8080, seeded with a demo corpus
```

Then open <http://localhost:8080/> for the dashboard: a search explorer, a
ranking playground that diffs two expressions and shows how each document
moved, and a counters view that bumps a counter and shows the score change
with the index untouched. It needs no build step and no network. Turn it off
with `--dashboard=false`; the API is unaffected either way.

### What it looks like

Every screenshot below is the dashboard running against the 60-document
`examples/demo-corpus.json`, which is multilingual on purpose.

**Counters — the thing Kaus is for.** A like, a view or a share mutates a
column in place, and the next query sees it. Here `p1` scores 5.558 at rank
#7, `likes` is bumped by 100, and the same query scores it 6.611 at rank #1 —
with the doc store version, the indexed document count and the counter row
count all unchanged. Nothing was reindexed and nothing was committed.

![The counters view: a counter bump changes the score with no reindex](docs/images/dashboard-counters.png)

**Ranking playground.** The expression compiles once and is evaluated per
document over fast fields, counters and request params. Edit it and run again
and the view diffs the two, showing how far each document moved.

![The ranking playground, scoring with an expression over a live counter](docs/images/dashboard-ranking.png)

**Search explorer.** Every example query is the real `kaus_core::query::Query`
AST, built from the index actually loaded, so nothing shown can drift from what
the engine accepts.

![The search explorer, running a query against the demo corpus](docs/images/dashboard-search.png)

**Analyzer.** Tokens, positions and byte offsets. The offsets matter here: in
Indic scripts one token spans several bytes per character, which is exactly the
case that quietly breaks highlighting elsewhere.

![The analyzer, showing tokens and byte offsets for Telugu text](docs/images/dashboard-analyzer.png)

**Aggregations** and **overview** — buckets with their share of the corpus, and
the node's liveness, readiness, replay checkpoint and request-path latency.

![The aggregations view](docs/images/dashboard-aggs.png)

![The overview: health, replay state, per-index stores and request latency](docs/images/dashboard-overview.png)

```bash
# create an index
curl -XPUT localhost:8080/v1/indices/posts -d @examples/posts-schema.json

# index a document
curl -XPOST localhost:8080/v1/indices/posts/_doc \
  -d '{"id":"p1","title":"hello world","created_at":1765000000000}'

# bump a counter — no reindex
curl -XPOST localhost:8080/v1/indices/posts/_counters \
  -d '{"id":"p1","ops":[{"kind":"incr","name":"likes","by":1}]}'

# search with an expression score
curl -XPOST localhost:8080/v1/indices/posts/_search -d '{
  "query": {"type":"match","field":"title","text":"hello"},
  "size": 10
}'
```

See [docs/deployment.md](docs/deployment.md) for Helm and the Kubernetes
operator, [docs/dashboard.md](docs/dashboard.md) for the dashboard, and
[docs/verification.md](docs/verification.md) for `scripts/verify.sh`, which
exercises every feature in this README against a real server.

[docs/benchmarks.md](docs/benchmarks.md) is the measured comparison against
OpenSearch; [docs/performance.md](docs/performance.md) is how the engine's own
hot paths were found and fixed, including two measurements that looked like
results and were not.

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
- **Aggregations**: terms, range, cardinality (**exact**, not approximate — the whole
  dataset is local, so there is no reason to estimate), value_count, stats, filter.
- **Documents**: upsert, field-level updates, create-if-absent, compare-and-set on a
  version, get/mget, read-your-writes.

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
Elasticsearch API on the same port: an existing client can be pointed at it
unchanged, and a request Kaus cannot express is refused by name rather than
quietly returning the wrong documents. See
[docs/elasticsearch-compatibility.md](docs/elasticsearch-compatibility.md) for
what that layer takes and what it refuses,
[COMPARISON.md](COMPARISON.md#migrating-from-opensearch) for the rest of the
differences and for the OpenSearch features that have no Kaus equivalent, and
[docs/migrating-from-opensearch.md](docs/migrating-from-opensearch.md) for the
move itself — `kausctl migrate schema` translates a mapping and tells you, field
by field, what will not survive the trip.

**Sloppy phrases diverge, and one case is a bug.** Differential testing against
OpenSearch 2.17.1 found two differences, both in Tantivy's phrase scorer:

- *A repeated term makes slop a no-op.* `"aa aa"` with `slop: 1` should reach a gap
  of one; Kaus matches the term twice at any distance. On a 50k corpus that was
  8,200 matches against OpenSearch's 7,711. **This one is a bug**: a sloppy phrase
  over a repeated term matches far too much. Distinct terms are unaffected and
  honour slop exactly.
- *A transposed phrase is not penalised.* Lucene charges two units of slop for a
  transposition and damps by `1/(1+distance)`, so `"beta alpha"` ranks below a gap
  of one. Kaus scores it identically to the exact phrase. Totals agree; the first
  page is ordered differently.

Both are pinned by runnable tests in `crates/kaus-server/tests/phrase_slop.rs`,
ignored by default so the suite stays green while the divergence stays visible:
`cargo test -p kaus-server --test phrase_slop -- --ignored`.

## What is not built yet

Being specific, because "early" is not useful on its own.

Two things that used to be on this list are now done, and are worth naming because
the list is only useful if it is current: there **are** published benchmarks, in
[docs/benchmarks.md](docs/benchmarks.md), measured against OpenSearch 2.17.1 by a
harness that brings both engines up itself; and `crates/kaus-parity` is that harness,
not the placeholder it once was. [docs/performance.md](docs/performance.md) records
how the engine was profiled and what the measurements got wrong along the way.

What is genuinely still missing:

- **Multi-replica mode.** The `EventSource` trait is there and the local write-ahead log
  implements it; a Kafka/Redpanda source is not written. Today Kaus is single-node.
- **S3 repositories.** Snapshot repositories work in OpenSearch's shape against a
  filesystem (`kausctl` and `PUT /v1/_snapshot/{repo}`); `s3` is refused by name
  rather than half-implemented, because a backup target that silently does not work
  is worse than one that is openly missing.
- **Online restore.** Restoring is an offline act: copy a backup into the index's
  snapshot directory and start the server. An online `_restore` would have to
  quiesce the index, swap its files and reopen it, and getting that wrong costs
  data rather than uptime.
- **Loading an OpenSearch snapshot.** Not possible and not planned — those hold
  Lucene codec files that Tantivy cannot read. Moving an index means translating
  the mapping and bulk-loading from a live cluster; see
  [docs/migrating-from-opensearch.md](docs/migrating-from-opensearch.md).
- **Authentication and authorization.** None. Do not expose this to a network you do not
  control.
- **Authorization, TLS, rate limiting and query cost limits**, each separately from
  authentication above. There is no concept of a user or a role, kausd serves plain
  HTTP, and an expensive-but-valid query is bounded only by its deadline.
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
  kaus-ingest      write-ahead log and the single writer
  kaus-snapshot    consistent snapshot and restore
  kaus-api         HTTP API and named queries
  kaus-server      the kausd binary
  kaus-cli         kausctl
  kaus-parity      differential + benchmark harness vs OpenSearch, and kaus-bench
operator/          Kubernetes operator (KausCluster CRD)
deploy/helm/kaus/  Helm chart
```

`SPEC.md` is the engine specification and the source of truth for behaviour.

## Related

[`Kaus-search/kaus`](https://github.com/Kaus-search/kaus) is the companion project: a
search engine built from first principles in Go, with a chapter and a lab for each
piece — inverted index, BM25, Levenshtein automata, FSTs, BKD trees, segments. It is
where the ideas here are explained rather than optimised, and it doubles as an
independent implementation to test shared primitives against.

## Licence

Apache-2.0.
