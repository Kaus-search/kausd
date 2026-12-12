# Kaus compared

An honest read on where Kaus sits next to OpenSearch/Elasticsearch, Vespa,
Typesense, Meilisearch, Quickwit — and next to the SQLite and Postgres full-text
indexes most people should try first.

This document contains **no performance claims**. Measured numbers belong in
[docs/benchmarks.md](docs/benchmarks.md); anything not measured is marked as
unmeasured design intent or left out.

For what Kaus does and the caveats attached to each feature, see
[FEATURES.md](FEATURES.md). For the short answers, [docs/faq.md](docs/faq.md).

---

## Start here: when **not** to use Kaus

Six reasons to close this tab. Each of them is disqualifying on its own.

**Your data does not fit on one machine.** This is the engine's defining limit, not
a soft recommendation. Kaus has no sharding, no routing and no cross-node query
merging, and gaining them is not a configuration change
([docs/adr/0001-single-machine-full-copy.md](docs/adr/0001-single-machine-full-copy.md)). Tens of gigabytes is the design
point; tens of terabytes is somebody else's problem. Write throughput is bounded by
one writer per index and cannot be raised by adding nodes.

**You need high availability today.** v0.1 is single-node. The Kafka/Redpanda event
source that would make a second replica useful does not exist — `EventSource` has
exactly two implementations, the local WAL and a test vector
(`crates/kaus-ingest/src/source.rs`). Run two replicas and you get two independent
engines that diverge. A single-replica Kaus is a single point of failure with a
restart-time RTO and a snapshot-interval RPO, and if the volume is lost there is
nothing to recover from, because snapshots never leave the local disk.

**You need authentication today.** There is none. No auth, no authorization, no
TLS, no rate limiting (`SECURITY.md`). Every endpoint, including index deletion, is
open to anything that can reach the port. A gateway in front gives you
authentication but not authorization: Kaus has no concept of a user, a role or an
index-level permission, so anyone past the gateway can delete any index.

**You need a mature ecosystem.** No managed service. No Logstash/Beats/Fluent Bit
integration. No Kibana or OpenSearch Dashboards. No official client libraries — the
API is JSON over HTTP with an OpenAPI document and that is the whole surface. No
Terraform provider. No Stack Overflow answers. If something breaks at 3 a.m., the
source is the documentation.

**You want someone else to run it.** Elastic Cloud, OpenSearch Service, Vespa
Cloud, Typesense Cloud and Meilisearch Cloud all exist. Kaus has a Docker image, a
Helm chart and an operator, and you are the operations team.

**A Postgres or SQLite index would do.** See
[the simpler option](#the-simpler-option-you-should-price-first). If your "search"
is a `WHERE` clause with a text match on a few hundred thousand rows, adding a
second datastore buys you a sync problem and a second thing to page on.

There is a seventh, softer reason: Kaus v0.1 has no mapping-update API and no index
aliases, so adding a field means creating a new index and reindexing, with a
cutover your clients can see.

---

## The case for Kaus, stated as narrowly as it actually is

Kaus is worth considering when **all** of the following hold:

1. **Your whole dataset fits on one machine**, with room for it to grow for as long
   as you care to plan.
2. **You rank a feed on fast-changing counters.** Likes, views, shares, comments —
   numbers that change far more often than the documents they belong to. Kaus
   mutates them in place in a separate store and reads them inside the scoring
   loop, so a like never costs a reindex (`crates/kaus-counters/`). In an
   Elasticsearch-family engine the same update rewrites the whole document through
   the indexing pipeline.
3. **Your ranking is a formula, not a plugin.** Expression scoring over fast fields,
   counters and per-request parameters, registered server-side as a named template
   so ranking ships without a client release (`crates/kaus-expr/`,
   `crates/kaus-api/src/named.rs`).
4. **You search multilingual text**, particularly Indic scripts, where a tokeniser
   that splits on "non-alphanumeric" characters fails silently.
   `crates/kaus-analysis/` is UAX #29 word segmentation with tests in Telugu,
   Tamil, Kannada, Malayalam and Hindi.
5. **You want to own the engine.** Apache-2.0, about 36,000 lines of Rust across
   fifteen crates (plus a 1,600-line Kubernetes operator), no JVM, one process,
   one binary. You can read all of it in a week.

Take any one of those away and one of the engines below is the better answer. In
particular: if you need (2) and (3) at a scale that does not fit on one machine,
the answer is Vespa, not a larger Kaus.

---

## The alternatives

Each of these is good at something, and the descriptions below are meant to be ones
their own maintainers would recognise.

### OpenSearch / Elasticsearch

The default for a reason. A mature distributed search engine with sharding,
replication and cluster coordination that genuinely work at scale; a very large
query DSL; aggregations that go far beyond anything here (date histograms,
percentiles, significant terms, pipeline aggregations, arbitrary sub-aggregation
nesting); rich analysis with stemmers, stop words, synonyms and language analyzers
for dozens of languages; Painless scripting and script_score; vector search;
highlighting; percolation; index lifecycle management; snapshot and restore to
object storage; cross-cluster replication and search; security with users, roles,
field- and document-level permissions; and the whole Kibana / OpenSearch Dashboards
and ingest ecosystem around it. Both are available as managed services from
multiple vendors.

The costs are real and well known: a JVM to tune, shard count decisions that are
hard to change, a coordination layer, and a document model where updating one
number rewrites the document.

### Vespa

**Vespa does everything Kaus does, and more, at far greater scale.** This is the
honest comparison and it should be stated plainly rather than buried.

Vespa has in-place attribute updates that do not reindex the document — the same
idea as Kaus's counter store, implemented and operated for a decade. It has a
ranking framework (rank profiles, rank features, tensor expressions, first-phase
and second-phase ranking, ONNX model inference) that is strictly more expressive
than Kaus's expression language. It has grouping and aggregation that is more
general than Kaus's collapse and aggregations. It has native vector search with
proper hybrid retrieval. It does all of this across a distributed cluster with
real-time writes, automatic data redistribution and no downtime, and it is
operated at very large scale in production by people who are not the authors of
this document.

The reasons people do not reach for it are adoption cost, not capability: a
larger conceptual surface (services.xml, content clusters, schemas, rank
profiles, document processors), a Java/C++ stack, and an operational model worth
learning properly before you depend on it.

**If you need what Vespa does at Vespa's scale, use Vespa.** Kaus exists because
there is a band below that where the cluster is mostly cost — not because Vespa
falls short.

### Typesense

A genuinely delightful search engine to run. Single binary, sensible defaults,
typo tolerance that works out of the box, excellent faceting, a clean API, good
client libraries, instant-search ergonomics, built-in vector and hybrid search, and
a real clustering story with Raft. The documentation is good and the project is
responsive. For an e-commerce or documentation search box it is often the right
answer and will cost you a tenth of the effort of anything else here.

What it is not built for is a feed ranking that blends recency decay, several
engagement counters and per-request personalisation into one formula. Typesense
ranking is text match, then a configurable list of sort fields with optional
`_eval` expressions — powerful for its purpose, and not an arbitrary scoring
function over live counters.

### Meilisearch

The best out-of-the-box relevance of anything in this list for a typical
search-as-you-type box, and the easiest to adopt. Prefix search, typo tolerance,
faceting and filtering are all excellent, the API is small and well designed, and
it ships vector and hybrid search. Ranking is a configurable list of ranking rules
plus sort and a filter expression language.

The same limitation applies as for Typesense: the ranking model is a pipeline of
rules, not an arbitrary expression over mutable counters evaluated per document.

### Quickwit

A sub-second search engine for **append-only** data — logs, traces, audit events —
with decoupled compute and storage. It indexes to object storage and searches
straight off it, which makes long retention genuinely cheap in a way nothing else
in this list can match, and it integrates with Grafana and the OpenTelemetry
ecosystem. Like Kaus it is built on Tantivy.

Its model is the point: documents are append-only and cannot be updated. That is
exactly right for logs and exactly wrong for a feed with mutable engagement counts.

### The simpler option you should price first

**SQLite FTS5** and **Postgres full-text search** (`tsvector`/`tsquery` with a GIN
index, plus `pg_trgm` for fuzzy matching and `pgvector` if you need embeddings) are
the right answer far more often than search-engine vendors suggest.

They give you: BM25-ish ranking (FTS5 has real BM25; Postgres has `ts_rank` and
`ts_rank_cd`), prefix matching, phrase queries, arbitrary SQL for filtering and
aggregation, transactions, one datastore instead of two, no sync pipeline, no
second thing to back up, no second thing to page on — and in Postgres, an in-place
`UPDATE` of a counter column is a single statement that no search engine's
indexing pipeline gets involved in.

Reach past them when you have a concrete reason: analysis a stemmer dictionary
cannot do (Indic scripts, CJK), a ranking formula SQL cannot express efficiently
over millions of candidates, result collapsing with inner hits, or latency targets
a sequential scan plus sort will not meet. **"We might need search later" is not a
reason.** Start with the index you already have, and move when it hurts.

---

## Feature matrix

**native** — implemented, no significant caveat.
**partial** — implemented with a caveat you must read before relying on it.
**missing** — not there.
**planned** — the design and the seam exist, the implementation does not.

Marks for other engines describe their generally available features; check their
own documentation before depending on anything here.

### Scale and operations

| | Kaus v0.1 | OpenSearch / ES | Vespa | Typesense | Meilisearch | Quickwit | SQLite FTS5 / Postgres |
|---|---|---|---|---|---|---|---|
| Dataset larger than one machine | **missing** (by design) | native | native | native | missing | native | missing |
| Sharding | **missing** (by design) | native | native | native | missing | native | missing |
| Replication / HA | **planned** — `EventSource` trait, no Kafka source | native | native | native (Raft) | partial | native | via the database's own replication |
| Automatic failover | **missing** | native | native | native | missing | native | database-dependent |
| Snapshot to object storage | **planned** — `SnapshotStore` trait, only `LocalDirStore` | native | native | native | native | native (it *is* the storage) | n/a |
| Authentication | **missing** | native | native | native | native | native | the database's |
| Authorization (roles, field/doc level) | **missing** | native | native | partial (scoped keys) | partial (tenant tokens) | partial | the database's |
| TLS on the API | **missing** | native | native | native | native | native | n/a |
| Rate limiting | **missing** | partial | partial | partial | partial | partial | n/a |
| Query cost limits | **missing** — deadline + pattern cap only | partial (circuit breakers) | native | partial | partial | partial | `statement_timeout` |
| Managed service | **missing** | native | native | native | native | native | everywhere |
| Kubernetes operator | **partial** — no leader election, `spec.indices` not applied | native | native | native | partial | native | n/a |
| Prometheus metrics | **native** | native | native | native | native | native | exporters |

### Query and ranking

| | Kaus v0.1 | OpenSearch / ES | Vespa | Typesense | Meilisearch | Quickwit | SQLite FTS5 / Postgres |
|---|---|---|---|---|---|---|---|
| BM25 | **native** (global IDF, see below) | native | native | native | native | native | FTS5 native; PG `ts_rank` |
| Boolean / filters | **native** | native | native | native | native | native | native (SQL) |
| Phrase, prefix, wildcard, regexp | **native** | native | native | partial | partial | native | partial |
| Fuzzy / typo tolerance | **partial** — `fuzzy` does not analyse its input | native | native | native | native | native | `pg_trgm` |
| Search-as-you-type | **partial** — shingle fields emit nothing below shingle size | native | native | native | native | partial | partial |
| Indic / UAX #29 tokenisation | **native** — the reason `kaus-analysis` exists | native | native | partial | partial | native | limited |
| Stemming / stop words / synonyms | **missing** | native | native | partial | partial | native | PG native |
| Custom analyzers over the API | **missing** — six built-ins, no registration route | native | native | partial | partial | partial | PG configurations |
| Expression / script ranking | **native** — compiled per query, over fast fields + counters + params | native (Painless) | native (rank profiles, tensors) | partial (`_eval`, sort rules) | partial (ranking rules) | missing | SQL expressions |
| Rank features (`saturation`, `sigmoid`, …) | **native** | native | native | missing | missing | missing | hand-written |
| Server-side ranking templates | **native** — `PUT /v1/q/{name}` | partial (search templates) | native | missing | missing | missing | views / functions |
| Collapse with inner hits | **native** — correct cross-segment merge | native | native | native (group_by) | missing | missing | window functions |
| Vector / kNN search | **missing** | native | native | native | native | missing | `pgvector`, `sqlite-vec` |
| Highlighting | **missing** | native | native | native | native | native | FTS5 `snippet()`, PG `ts_headline` |
| Nested / parent-child documents | **missing** | native | native | missing | missing | missing | joins |
| Percolation / saved queries | **missing** | native | partial | missing | missing | missing | triggers |
| Cross-index search | **missing** | native | native | native | native (federated) | native | SQL unions |

### Aggregations

| | Kaus v0.1 | OpenSearch / ES | Vespa | Typesense | Meilisearch | Quickwit | SQLite FTS5 / Postgres |
|---|---|---|---|---|---|---|---|
| terms, range, stats, value_count | **native** | native | native | native (facets) | native (facets) | native | `GROUP BY` |
| cardinality | **native and exact** — not a sketch | partial (HyperLogLog++) | native | partial | partial | partial | `COUNT(DISTINCT)` |
| filter aggregation with sub-aggs | **native** | native | native | partial | partial | partial | SQL |
| Sub-aggregations under terms/range | **missing** | native | native | missing | missing | partial | SQL |
| Date histogram | **missing** | native | native | partial | missing | native | `date_trunc` |
| Percentiles | **missing** | native | native | missing | missing | native | `percentile_cont` |
| Pipeline aggregations | **missing** | native | partial | missing | missing | missing | SQL |

### Writes and consistency

| | Kaus v0.1 | OpenSearch / ES | Vespa | Typesense | Meilisearch | Quickwit | SQLite FTS5 / Postgres |
|---|---|---|---|---|---|---|---|
| Document update | **native** — but reindexes the whole document | native (same) | native | native | native | **missing** (append-only) | native |
| **In-place counter update without reindex** | **native** — the engine's reason to exist | missing | native (attributes) | missing | missing | missing | native (`UPDATE`) |
| Compare-and-set on a version | **native** | native | native | missing | missing | missing | native |
| Read-your-writes without refresh | **native** for the doc store and counters; index reads still wait for a commit | partial | native | partial | partial | missing | native |
| Bulk ingest | **partial** — applies one event at a time, no fsync amortisation | native | native | native | native | native | `COPY` |
| Dynamic mapping | **missing** (deliberately) | native | missing | partial | native | partial | n/a |
| Mapping / schema update | **missing** — recreate and reindex | partial | native | partial | native | partial | `ALTER TABLE` |
| Index aliases | **missing** | native | n/a | native | native | partial | views |
| Deep pagination | **native** — signed cursors | native (search_after / PIT) | native | partial | partial | native | `OFFSET` / keyset |
| Exact total hit count | **native** — always exact, `track_total_hits` is ignored | partial (capped at 10 000 by default) | native | native | partial | partial | native |

Several marks above carry caveats serious enough to repeat here:

- **Fuzzy — partial.** The `fuzzy` query builds a term from the raw input without
  running the field's analyzer, so `"Anitta"` finds nothing on a lowercasing field
  while `"anitta"` works. `match` with `fuzziness` analyses first and is what you
  usually want. Also, the default tier gives 0 edits below 5 characters, so a short
  typo matches nothing.
- **Bulk ingest — partial.** `_bulk` saves HTTP round trips and nothing else: each
  line is a separate WAL append and a separate apply under the index write lock.
  Under `--wal-sync always` that is one device flush per document.
- **Deep pagination — native, with a sharp edge.** A cursor is pinned to the
  reader generation, and every commit bumps it. On an index taking writes with the
  default 1000 ms commit interval a cursor is valid for about a second. Cursors
  iterate a quiet index; they do not page a live feed.
- **Expression ranking — native, but it reads `null` when you get the schema
  wrong.** An expression can only read a field declared `fast: true`. A non-fast
  field reads as `Value::Null` **silently** — not an error — and null arithmetic
  collapses the score to 0.0. There is no warning; the results are just wrong.
- **Exact `cardinality` and collapse — native, and they cost memory.**
  `cardinality` holds every distinct value in a hash set; collapse holds every
  distinct group in the matching set. Both are the honest price of an exact answer
  on a local dataset, and both are unbounded by anything except the request
  deadline, because there is no query cost limiter.
- **Exact total hit count — native, and `track_total_hits` is ignored.** `total` is
  always exact, so there is no capped mode to fall back to for performance.

---

## Migrating from OpenSearch

### Kaus's own query DSL is not compatible, and that is deliberate

Kaus's query AST is **externally tagged**: every node carries a `"type"` field.

```json
{"query": {"type": "match", "field": "title", "text": "keyboard"}}
```

not

```json
{"query": {"match": {"title": "keyboard"}}}
```

This is not an oversight. A dialect that looks like Elasticsearch but differs in
a dozen silent places is worse than one that obviously differs: it invites you to
paste a query that parses, runs and returns subtly different results.

So Kaus does not offer a *dialect*. It offers the real thing alongside: the
Elasticsearch API, on the same port, at the paths clients already use — and that
layer **refuses by name** everything it cannot express exactly.

```
POST /things/_search          # Elasticsearch's shape, translated
POST /v1/indices/things/_search   # Kaus's own
```

An existing client can be pointed at Kaus unchanged. Where a clause has no Kaus
equivalent — `nested`, the geo queries, a percentage `minimum_should_match` —
the request fails with a message saying so, rather than returning a plausible
page of the wrong documents. Scoring scripts written in Painless are compiled
into Kaus expressions, and any construct the compiler does not take is a compile
error quoting the line, never a silent approximation.

[docs/elasticsearch-compatibility.md](docs/elasticsearch-compatibility.md) lists
exactly what works, what is refused and why, and what is translated but not
exactly. The native AST is in `crates/kaus-core/src/query.rs` and the full route
list is in `crates/kaus-api/openapi.yaml`.

### BM25 scores will differ, and absolute-score thresholds need re-tuning

Kaus computes IDF **globally over one full copy**. A sharded engine computes IDF
**per shard**, so a term's score in OpenSearch depends on which shard a document
landed on. Rank order between the two is close; absolute scores are not.

The practical consequence: **if any of your logic tiers results by absolute score —
`if (score > 4.2) show_as_exact_match()`, a `min_score` cutoff copied across, a
relevance threshold in a client — that logic will behave differently and must be
re-tuned against Kaus's own score distribution.** Logic that uses only rank order
is unaffected. This is the first thing to check when results look wrong, and it is
a design consequence, not a bug
([docs/adr/0001-single-machine-full-copy.md](docs/adr/0001-single-machine-full-copy.md), [SPEC.md](SPEC.md)).

Two smaller scoring differences worth knowing:

- `filter` clauses in Kaus score **exactly zero**, enforced by wrapping them in a
  zero-boost constant-score query. OpenSearch also does not score filters, but if
  you have been using `must` for filtering, moving those clauses changes scores.
- `script_filter` matches contribute **0.0**, not the inner query's score.

### Features with no Kaus equivalent

Before you plan a migration, check your current usage for these. There is no
replacement for any of them, and in most cases no plan for one:

| OpenSearch feature | In Kaus |
|---|---|
| Sharding, replicas, cross-cluster search/replication | nothing |
| Security plugin: users, roles, field/document-level security | nothing |
| Snapshot and restore to S3 | nothing; local-disk snapshots only |
| Index lifecycle management, rollover, hot/warm/cold | nothing |
| Index aliases | nothing |
| Reindex API, update-by-query | nothing (`delete_by_query` exists as a bulk op) |
| Dynamic mapping, mapping updates | nothing; recreate the index |
| Ingest pipelines, Logstash, Beats, Fluent Bit | nothing |
| Painless scripts | `kaus-expr` — a fixed set of 21 functions, no loops, no field writes |
| Vector / kNN search, hybrid search | nothing |
| Highlighting, suggesters | nothing |
| Nested documents, parent-child joins | nothing |
| Percolate queries | nothing |
| Date histogram, percentiles, significant terms, pipeline aggs | nothing |
| Sub-aggregations under `terms` / `range` | only under `filter` |
| Stemmers, stop words, synonyms, language analyzers | nothing; six built-in analyzers, none of them stemming |
| Custom analyzers defined in a mapping | nothing; you can only name a built-in |
| Scroll API | cursors — client-side, and invalidated by a commit |
| `search_after` | cursors |
| Dashboards / Kibana | nothing; `/metrics` and whatever you build |

### Behavioural differences that will not raise an error

These produce different results rather than failures, which makes them the
expensive ones to find late:

- `track_total_hits` is **accepted and ignored**; `total` is always exact. If you
  depended on the capped behaviour for performance, there is nothing to cap.
- An **empty `sort` means `_score` descending**, but an explicit sort key is taken
  literally. `{"field": "_score"}` sorts **ascending** — you must write
  `{"field": "_score", "desc": true}`.
- **Keyword ranges compare lexicographically.** `{"gte": "9"}` excludes `"10"`.
- **Date range bounds are floored to whole seconds** in the inverted index, while
  expressions reading the same field's fast field see full milliseconds.
- **An empty `terms` list matches nothing.**
- **Multi-valued fields count every value** in `value_count`, `stats` and
  `cardinality`.
- There is **no dynamic mapping**, so a document carrying an undeclared field is a
  400 rather than a new mapping entry.
- `cardinality` is **exact**, so a number that was an estimate before is now a fact
  — and costs memory proportional to the distinct values.

### What to migrate first

If you are evaluating seriously, port one read path end to end rather than the
whole mapping: pick the ranked query that costs you the most in counter-update
reindexing, express its ranking as a Kaus expression, register it as a named
template, and compare rank order (not absolute scores) against production on a real
corpus. That exercises the three things Kaus is actually for — counters, expression
ranking, collapse — and will tell you within a day whether the other twenty
features you would lose are ones you use.

---

## Performance

There are deliberately no performance numbers in this document, and no claim
anywhere that Kaus is faster than anything else.

Measured results live in [docs/benchmarks.md](docs/benchmarks.md). Until a number
appears there with a reproducible method attached, treat every performance
statement about Kaus as **unmeasured design intent**. `CONTRIBUTING.md` makes this a
rule for the project: "Do not write performance claims into docs without a
reproducible benchmark behind them."

The `SPEC.md` target of "p99 under 100 ms on the request path" has since been
measured rather than asserted: every one of the sixty query shapes in
`docs/benchmarks.md` meets it, the slowest at 12.6 ms. It is worth knowing that it
did not always — deep pagination sat at 120.9 ms until the dictionary work recorded
in [docs/performance.md](docs/performance.md), and nobody would have known, because
the target had never been checked against a measurement.

What can be said without measuring anything is architectural, and cuts both ways:

- A counter update does not touch the inverted index at all, so it does not cause a
  reindex. That is a structural property of the write path
  (`crates/kaus-ingest/src/writer.rs`), not a benchmark result.
- Expression evaluation opens columnar readers once per segment and resolves field
  and counter slots once per request, so the per-document cost is a slot lookup, a
  column read and the expression's closure tree
  (`crates/kaus-query/src/script.rs`).
- Against that: every query takes a counter snapshot, and under a continuous write
  stream that is an O(documents-with-counters) shallow copy per query
  (`crates/kaus-counters/src/lib.rs`). A query-per-write workload pays for it.
- Collapse holds every distinct group in the matching set in memory
  (`crates/kaus-collect/src/collapse.rs`).
- `cardinality` holds every distinct value in memory (`crates/kaus-collect/src/aggs.rs`).
- There is no query cost limiter, so an expensive-but-valid query is bounded only
  by its deadline — after the memory has already been allocated.

Whether any of that nets out well for your workload is a question for a benchmark
against your corpus, which is what `docs/deployment.md` tells you to run before
sizing anything.
