# Kaus

**A search engine for when your whole dataset fits on one machine.**

Drop sharding, routing and cluster consensus, and spend the complexity budget on the
things a ranked feed actually needs: counters that update in place, and ranking you
write as an expression instead of a plugin.

```bash
docker compose up        # kausd on :8080, demo corpus loaded, dashboard included
```

> **Early.** One author, no production users. Authentication, authorization and
> TLS exist but are **off unless configured** — an unconfigured kausd permits
> everything to anyone who can reach the port.
> [What is not built yet](#what-is-not-built-yet) is specific about the rest.

---

## Try it

Everything below is real output from a running server, not an illustration.

**Create an index** from a schema:

```bash
curl -XPUT localhost:8080/v1/indices/posts \
  -H 'content-type: application/json' -d @examples/posts-schema.json
```
```json
{"acknowledged":true,"index":"posts","created":true}
```

**Index a document.** The response tells you its version and its offset in the write
log, so you always know what was durable:

```bash
curl -XPOST localhost:8080/v1/indices/posts/_doc \
  -H 'content-type: application/json' \
  -d '{"id":"p2","title":"Hello again","author_id":"a2","language":"en","created_at":1765000500000,"published":true}'
```
```json
{"index":"posts","id":"p2","result":"created","offset":1,"version":1}
```

**Search:**

```bash
curl -XPOST localhost:8080/v1/indices/posts/_search \
  -H 'content-type: application/json' \
  -d '{"query":{"type":"match","field":"title","text":"hello"},"size":2,"source":["title"]}'
```
```json
{"took_ms":0,"total":2,"timed_out":false,
 "hits":[{"id":"p1","score":0.1823216,"source":{"title":"Hello world"}},
         {"id":"p2","score":0.1823216,"source":{"title":"Hello again"}}]}
```

Two posts, tied on relevance. Now the part Kaus exists for.

---

## The thing it does that the others don't

### A like changes the ranking. Nothing is reindexed.

Bump a counter:

```bash
curl -XPOST localhost:8080/v1/indices/posts/_counters \
  -H 'content-type: application/json' \
  -d '{"id":"p2","ops":[{"kind":"incr","name":"likes","by":100}]}'
```
```json
{"index":"posts","id":"p2","result":"updated","offset":2}
```

Run the same query, scored by an expression over that counter:

```bash
curl -XPOST localhost:8080/v1/indices/posts/_search \
  -H 'content-type: application/json' -d '{
  "query": {"type":"script_score",
            "query": {"type":"match","field":"title","text":"hello"},
            "expr":  "score() * saturation(counter(\"likes\"), 50.0)",
            "mode":  "replace"},
  "size": 2, "source": ["title"]}'
```
```
p2  score=0.1215  Hello again      ← 100 likes
p1  score=0.0000  Hello world      ← none
```

The document was never rewritten. No read-modify-write, no indexing pipeline, no
commit. On the benchmark corpus a counter bump costs **0.06 ms at p50 and sustains
13,354 ops/s**, against 0.40 ms and 2,247 ops/s for the equivalent OpenSearch
scripted update.

That is the whole pitch: if your ranking depends on numbers that change far more
often than your documents do, everything else is downstream of this.

### Ranking is configuration, not a plugin

The expression compiles once and is evaluated per document over fast fields, live
counters and per-request parameters:

```
score() * saturation(counter("likes"), 50)
       * exp(-0.000000005 * (now() - field("created_at")))
       * (contains(param("followed_ids"), field("author_id")) ? 1.5 : 1.0)
```

Register it under a name, and clients call the name. Change the ranking without
shipping a binary:

```bash
PUT /v1/q/home_feed              # filters + ranking + collapse + sort
GET /v1/q/home_feed?user_id=42
```

### Aggregations are exact

`cardinality` counts distinct values exactly rather than estimating — the whole
dataset is local, so there is nothing to approximate:

```bash
-d '{"query":{"type":"match_all"},"size":0,
     "aggs":{"by_author":{"type":"terms","field":"author_id","size":10}}}'
```
```json
{"aggs":{"by_author":{"buckets":[{"key":"a1","doc_count":1},
                                 {"key":"a2","doc_count":1}]}}}
```

### Indic text tokenises correctly

UAX #29 word segmentation, so Telugu, Hindi, Tamil, Kannada and Malayalam break at
word boundaries instead of fracturing at vowel signs and viramas — the failure that
quietly corrupts highlighting elsewhere.

---

## Is Kaus for you?

**Use it when** your data fits one machine (tens of gigabytes, not tens of
terabytes), your ranking depends on fast-moving counters, and you would rather
operate one binary than a cluster.

**Do not use it when** any one of these is true — each is disqualifying on its own:

| | |
|---|---|
| **Your data outgrows one machine and you want that handled for you** | An index can now name the node holding each shard, so a dataset can be spread over several machines — but by hand, in the schema, with no rebalancing, no automatic promotion and no schema propagation. Growing a cluster is an operator editing a placement and reindexing, not a number going up ([docs/sharding.md](docs/sharding.md)). |
| **You need managed, fine-grained security** | Users, API keys, roles and TLS exist, and all of it is off until you configure it. The granularity stops at the index: no document-level or field-level security, no mTLS client certificates, no OIDC, no audit log ([SECURITY.md](SECURITY.md)). |
| **You need automatic failover today** | Replication works and promotion is safe, but nothing yet decides *when* to promote. That is an operator action or an API call. |
| **You need a mature ecosystem** | No managed service, no Kibana, no Logstash/Beats, no official client libraries, no Stack Overflow answers. The source is the documentation. |
| **You want someone else to run it** | There is a Docker image, a Helm chart and an operator. You are the operations team. |
| **Postgres or SQLite would do** | If your search is a `WHERE` clause with a text match over a few hundred thousand rows, a second datastore buys you a sync problem and a second thing to be paged about. |

**Vespa** is the honest comparison: it genuinely does all of this, at much larger
scale, and is a much larger system to adopt. If you need Vespa, use Vespa.

---

## Kaus vs OpenSearch

| | Kaus v0.1 | OpenSearch |
|---|---|---|
| **Shape** | one process, one machine, whole dataset | distributed cluster, sharded |
| **Counter updates** | in place, ~0.06 ms, no reindex | scripted update: read, merge, reindex |
| **Query latency** | ahead at the median, behind at the tail | the baseline |
| **Indexing** | 45k–59k docs/s at matched durability | 31k–40k docs/s |
| **Memory** | tracks the corpus: ~270 MB fixed plus **196 B per document** | a fixed heap, 1.5 GB as shipped, independent of corpus |
| **Ranking** | compiled expressions over fast fields and live counters | Painless scripts |
| **API** | its own, plus the Elasticsearch API on the same port | the Elasticsearch API |
| **High availability** | followers replay a shared Kafka log, fenced by epoch; failover is manual | native, mature |
| **Auth / TLS** | users, API keys, index-level roles, HTTPS served directly — all off by default; no document- or field-level security | native, and finer-grained |
| **Aggregations** | terms, range, stats, cardinality (exact), value_count, filter, nested | far richer: date histogram, percentiles, pipelines |
| **Analysis** | 6 analyzers, no stemming or synonyms | stemmers, stop words, synonyms, many languages |
| **Maturity** | v0.1, one author, no production users | years of production use |

Full query-by-query comparison: **[docs/queries.md](docs/queries.md)** — 60 shapes
with the OpenSearch equivalent beside each, generated from the suite CI runs.

What it costs to run — memory, disk and CPU, measured against OpenSearch on the
same corpus — is **[docs/sizing.md](docs/sizing.md)**. Ten worked examples of
what people actually ask a search engine to do, each runnable and each checked
by CI, are in **[examples/](examples/README.md)**.

The indexing row above is a like-for-like comparison: both engines, same machine,
same 50,000-document corpus. Bulk ingest at a different scale is a different
question, and **[docs/throughput.md](docs/throughput.md)** answers it with
measurements on 20,000,000 documents — what one index does, what several do, and
where the ceiling is.

---

## How fast it is

Measured against OpenSearch 2.17.1 on the same machine and the same 50,000-document
corpus, by a harness that brings both engines up itself and refuses to report a
comparison it could not run.

| | Kaus | OpenSearch |
|---|---|---|
| **Indexing, same durability** | 45,000–59,000 docs/s | 31,000–40,000 — Kaus **1.15x–1.90x** |
| Indexing, each at its default | 72k–75k docs/s | 28k–33k, but doing more durable work |
| Queries faster at p50 | **35–44 of 60 shapes** | the rest |
| Queries faster at p95 | 14–31 of 60 shapes | **the rest — OpenSearch is ahead here** |
| On disk, index against index | 22.4 MiB | **17.0 MiB** |
| Counter bump | **0.06 ms p50, 13,354 ops/s** | 0.40 ms, 2,247 ops/s |
| Same documents returned | 21 of 21 filter-only cases, 10 of 10 aggregations exact | |

**Those indexing figures are ranges, and the range is the honest answer.** Fifty
thousand documents load in about a second. A second is not long enough for a JVM
to finish compiling its hot paths, so what the number says depends mostly on how
warm OpenSearch happened to be when the run started. Across six clean runs on an
idle machine, OpenSearch climbed from 31,183 to 39,279 docs/s while Kaus sat
between 45,211 and 59,355 — the same engines, the same corpus, and a ratio that
fell from 1.90x to 1.15x purely as the JVM warmed up. **The 1.15x is the one to
believe**, and an earlier version of this file published the 1.90x as though it
were the result. [docs/benchmarks.md](docs/benchmarks.md) records how that
happened.

So read the ratio as "somewhere between a little faster and much faster at this
size, and this size is too small to tell you which". A corpus large enough to
settle it is a corpus that does not fit on the machine that was asking — which
is its own finding, and the reason the harness now streams its corpus instead of
holding it.

The comparison itself is like-for-like. OpenSearch fsyncs its translog per bulk
request by default; Kaus's default fsyncs on the commit tick instead, so the
second row is not matched and flatters Kaus. The first row is matched: Kaus run
with `--wal-sync always`, which after [this change](docs/benchmarks.md) means one
fsync per bulk request, exactly what OpenSearch does. Until a request stopped
flushing the log once per *document*, matching OpenSearch's durability was not
even affordable.

**Kaus is behind at the tail, and that is not a rounding error.** Kaus's p95 is
1.37x its own p50 where OpenSearch's is 1.16x: it wins the median and gives some
of it back on the slow 5%. The worst shapes are aggregations over the whole
corpus — `agg_terms_multivalued` answers in 1.12 ms against OpenSearch's 0.31 —
and the cause is known and written down: one rank query per document to map it
onto a multi-valued column, which a full scan should not need at all.

**The disk row is a trade, not a loss.** Kaus indexes shingles and edge-ngrams for
`search_as_you_type`, and a folded subfield for case-insensitive keywords;
OpenSearch indexes neither and does that work at query time instead. Kaus pays
5 MiB for it and wins eight of the nine prefix and phrase shapes — `prefix_keyword`
by 2.05x. Smaller on disk and faster at type-ahead are the same dial.

[docs/benchmarks.md](docs/benchmarks.md) names every shape Kaus loses rather than
averaging them away, and records how these were measured — including the run that
had to be thrown out.

---

## Documentation

| | |
|---|---|
| [docs/queries.md](docs/queries.md) | Every query shape, with its OpenSearch equivalent. Generated from the test suite. |
| [FEATURES.md](FEATURES.md) | Complete feature inventory, every caveat attached |
| [docs/benchmarks.md](docs/benchmarks.md) | Measured against OpenSearch, and how the hot paths were found |
| [docs/architecture.md](docs/architecture.md) | The read path and the write path |
| [docs/deployment.md](docs/deployment.md) | Docker, Helm, the Kubernetes operator, replication |
| [docs/opensearch.md](docs/opensearch.md) | Compatibility layer and migrating an index |
| [docs/sizing.md](docs/sizing.md) | What it costs to run: memory, disk and CPU against OpenSearch on the same corpus |
| [docs/throughput.md](docs/throughput.md) | Where the write ceiling is, and the five explanations that were wrong |
| [docs/sharding.md](docs/sharding.md) | What sharding costs, what routing buys, and why they are not the same question |
| [docs/comparison.md](docs/comparison.md) | 0.1, 0.2 and OpenSearch over the same corpus |
| [CHANGELOG.md](CHANGELOG.md) | What each version added, cost, and still does not do |
| [examples/](examples/README.md) | Ten worked cases, each runnable, each checked by CI |
| [docs/faq.md](docs/faq.md) | Short answers |
| [SPEC.md](SPEC.md) | The source of truth for behaviour |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Build, test, verify, benchmark |

The dashboard at <http://localhost:8080/> is a search explorer, a ranking playground
that diffs two expressions and shows how each document moved, an analyzer view, and
a counters view. No build step, no network.

![The counters view: a counter bump changes the score with no reindex](docs/images/dashboard-counters.png)

---

## What it supports

**Text** — match, multi-match with per-field boosts, phrase, phrase-prefix
(search-as-you-type), prefix, fuzzy with length-tiered edit distance, regexp,
wildcard, case-insensitive variants.
**Structure** — term, terms, range, exists, boolean with `minimum_should_match`,
constant-score filters.
**Ranking** — expression scoring and filtering, rank features (`saturation`,
`log_feature`, `sigmoid`, `linear`), custom sort keys.
**Grouping** — collapse by a field, with inner hits.
**Aggregations** — terms, range, cardinality (exact), value_count, stats, filter,
nested.
**Documents** — upsert, field-level updates, create-if-absent, compare-and-set on a
version, get/mget, read-your-writes.
**Paging** — `search_after` cursors, signed and refused once the index commits
underneath them; `scroll` on a pinned point-in-time reader for jobs that walk a
whole index.
**Sharding, within one machine** — an index can be declared with `shards` and a
`routing_field`, splitting it into that many Tantivy indices in one process. A
search with `?routing=` goes to the single shard that can hold its answers and
costs what an unsharded search costs; a search without one asks every shard and
merges, with collection statistics summed across them so scores mean the same
thing everywhere. It buys query throughput, not capacity, and it is a trade
rather than a free win: at 16 shards, 1.7x OpenSearch's queries with a p95
less than half of its, in a fifth of its memory, at 88% of its indexing
rate. At 4 shards the sides swap -- 19% faster indexing, queries level.
[docs/comparison.md](docs/comparison.md) has both tables and says what the
older 2.5x figure on this page was measuring;
[docs/sharding.md](docs/sharding.md) has the reasoning.
**Sharding across machines** — an index can name the node holding each shard
(`shard_nodes`), and each node is started with `--node-id` and `--peer
id=url`. A node opens only the shards named for it, and a request carrying a
routing key can go to any node: one that routes elsewhere is forwarded to the
node that holds the shard and its answer returned unchanged, with a bulk
request split by node and each share sent once. A search *without* a routing
key is scattered to every node and merged, with the cluster's term statistics
summed first so the scores can be compared; `search_type=query_then_fetch`
skips that round trip, and `allow_partial_search_results` — false by default,
unlike Elasticsearch — decides whether a search answers at all when a node
does not. Work that still needs every shard on one node, such as a count or a
delete by query, is refused rather than answered from the shards that happen
to be local, because a partial answer reported as a whole one is worse than no
answer. [docs/sharding.md](docs/sharding.md) has the table of what answers and
what refuses.
**Write streams** — one index can have several logs and writers, chosen by
hashing the document id, so writes to different documents stop queueing behind
each other. Still one index on one machine: see
[docs/throughput.md](docs/throughput.md) for what that is and is not worth.
**Replication** — two shapes. Followers replay a shared Kafka/Redpanda log, with
roles changing at runtime through `PUT /v1/_cluster/role`, fenced by epoch; or a
shard names several nodes, the first leading it and the rest holding copies that
a write reaches before the client is answered and that reads fall back to when
the leader does not reply ([docs/replication.md](docs/replication.md)). Neither
promotes anything on its own.
**Backup and restore** — snapshot repositories in OpenSearch's shape, `fs` and
`s3`. One call backs up or restores across the whole cluster; a restore will not
restore over an index that already exists.
**Security** — a credentials file of users (argon2id), API keys (SHA-256) and
Elasticsearch-shaped roles, checked by one middleware in front of every route;
HTTPS served directly from `--tls-cert`; a cost ceiling on every request; and a
token-bucket rate limit per caller. All of it off until configured.

Several of these carry caveats that will surprise you: `fuzzy` does not analyse its
input, date ranges are second-granular while fast-field reads are millisecond-granular,
keyword ranges compare lexicographically, and a cursor is invalidated by the next
commit. [FEATURES.md](FEATURES.md) lists every one against the code.

**BM25 scores will differ from OpenSearch.** Kaus computes IDF over the whole
collection — over one full copy when unsharded, and over statistics summed from
every shard when sharded, which is why sharding Kaus does not change its scores.
OpenSearch computes IDF per shard by default. Rank order is close, absolute scores
are not — if you tier results by absolute score, that logic needs re-tuning.

## What is not built yet

- **A cluster that runs itself.** The pieces are there — shards placed on named
  nodes, a second copy of each, requests forwarded, searches scattered and
  merged — but the placement is written by hand in the index's schema, and
  nothing rebalances it, nothing promotes a copy when the node leading a shard
  goes, and nothing propagates a schema, so an index must be created on every
  node that will hold part of it. This is the single biggest thing Kaus does
  not do, and it is what 1.0 is for.
- **Aggregations, collapse, sorting and cursors across shards.** They need a
  routing key. None can be merged correctly from each shard's finished results,
  and a plausible wrong number is worse than a refusal.
- **Security beyond the index.** No document-level or field-level security, no
  mTLS client certificates, no OIDC, no audit log. A role grants or refuses a
  whole index.
- **Restoring in place.** A restore will not restore over an index that already
  exists; rolling one back is restore-under-another-name and move the alias, or
  delete and restore.
- **Loading an OpenSearch snapshot.** Not possible and not planned — those hold
  Lucene codec files Tantivy cannot read. Move an index by translating the mapping
  and bulk-loading; see [docs/opensearch.md](docs/opensearch.md).
- **Changing a field.** Fields can be *added* to an existing index, which
  rebuilds it from the doc store; a field that exists cannot be retyped or
  removed, and that rebuild needs a single-shard index. There is no reindex
  API.

Feature by feature: [FEATURES.md](FEATURES.md#not-implemented).

## Build

```bash
cargo build --release --bin kausd
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all
```

[CONTRIBUTING.md](CONTRIBUTING.md) has the rest: the end-to-end verification script,
the benchmark loops, and the repository layout.

## Related

[`Kaus-search/kaus`](https://github.com/Kaus-search/kaus) is the companion project: a
search engine built from first principles in Go, with a chapter and a lab for each
piece — inverted index, BM25, Levenshtein automata, FSTs, BKD trees, segments. It is
where these ideas are explained rather than optimised.

## Licence

Apache-2.0, the same licence as OpenSearch. See [LICENSE](LICENSE).
