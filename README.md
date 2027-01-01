<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/img/wagon-lockup-dark.svg">
  <img src="site/img/wagon-lockup-light.svg" alt="Wagon" width="260">
</picture>

# Wagon

**A search engine for ranked feeds, where the numbers change more often than the
documents.**

Wagon (`wagond`) is a Tantivy-based search engine in Rust with an
Elasticsearch-compatible HTTP surface. It does two things the Elasticsearch
family does not do cheaply: it updates counters **in place**, without
reindexing the document, and it lets you write ranking as a **compiled
expression** over fast fields, live counters and per-request parameters rather
than as a scripting plugin.

```bash
docker compose up        # wagond on :8080, demo corpus loaded, dashboard included
python3 scripts/demo.py  # a like reorders the results; no document is rewritten
```

**It is not a drop-in replacement for OpenSearch.** A large part of the API is
there and a differential suite checks 60 query shapes against a real
OpenSearch, but there is no cross-index `/_search`, and no document- or field-level security. A stored vector is
`f32` -- only the HNSW graph over it is quantised to `i8` -- so a
768-dimension corpus still costs 3 KB a document in the index itself.
[FEATURES.md](FEATURES.md#not-implemented) is the specific list, with the
code cited for each.

> **Young.** One author, **no production users**. The version
> number, past 1.0, says the API and the on-disk format are settled enough to build
> against; it does not say a large installed base has shaken the bugs out.
> Authentication, authorization, TLS and request limits all exist and are
> **off unless configured** — an unconfigured `wagond` permits everything to
> anyone who can reach the port. It says so loudly at startup, which is the
> only reason that default is defensible.

---

## Install

**Docker** — nothing to build:

```bash
git clone https://github.com/wagonse/wagon && cd wagon
docker compose up          # wagond on :8080, demo corpus, dashboard
```

Or straight from the published image, no clone:

```bash
docker run -p 8080:8080 ghcr.io/wagonse/wagond:2.0.1
```

It is public and needs no login. Open <http://localhost:8080> in a browser
for the dashboard; `curl` the same URL and you get the version banner
instead, because the root answers to whoever asked.

**Binary** — [the release page](https://github.com/wagonse/wagon/releases/latest)
has builds for Linux and macOS, x86-64 and arm64:

```bash
tar xzf wagon-*.tar.gz && ./wagon-*/wagond --data-dir ./data
```

**From source** — stable Rust; the toolchain is pinned in `rust-toolchain.toml`:

```bash
cargo build --release --bin wagond --bin wagonctl
```

Kubernetes, Helm, the operator, replication and every flag:
[docs/deployment.md](docs/deployment.md).

---

## The thing it does that the others don't

A counter bump changes the ranking. Nothing is reindexed.

```bash
curl -XPOST localhost:8080/v1/indices/products/_counters \
  -H 'content-type: application/json' \
  -d '{"id":"p2","ops":[{"kind":"incr","name":"likes","by":100}]}'
```

Score by an expression over that counter, combined with text relevance:

```json
{"query": {"type": "script_score",
           "mode": "multiply",
           "query": {"type": "match", "field": "title", "text": "aurora"},
           "expr": "1.0 + saturation(counter(\"likes\"), 1000.0)"}}
```

The ranking moves and every document stays at the version it had.
`scripts/demo.py` shows exactly this and **exits non-zero if the order does not
change**, so a green run means it really happened.

In the Elasticsearch family the same thing is a read-modify-write of the whole
document and a wait for the refresh. The expression language, its two dozen
functions and the cost model are in
[FEATURES.md](FEATURES.md#ranking-and-expressions);
every query shape with its OpenSearch equivalent is in
[docs/queries.md](docs/queries.md).

---

## Is Wagon for you?

**Use it when** your ranking depends on fast-moving counters, your corpus fits
comfortably in the memory of the machines you are willing to buy, and you would
rather operate one binary than a cluster.

**Do not use it when** any one of these is true — each is disqualifying on its
own:

| | |
|---|---|
| **You are at a scale nobody has run** | The inverted index is memory-mapped, so it was never required to fit in RAM, and the document store's per-document entry — the part that did grow with document count — can now be capped, measured flat at 8 MB across corpora from 300 thousand to 2 million documents ([docs/memory.md](docs/memory.md)). What remains true is that the largest run anyone has done here is a few million documents on one laptop. The ceiling is no longer memory; it is that nothing above that scale has been tried. |
| **You need a cluster that rebalances itself** | Shards can be moved between nodes ([docs/sharding.md](docs/sharding.md)), and a drained node gives its shards up cleanly. But a move is cold — writes to that shard are refused for its duration — placement is still written by hand, and nothing decides on its own that a shard should go somewhere else. |
| **You need automatic failover outside Kubernetes** | The Kubernetes operator does promote a copy when a leader's pod goes, borrowing etcd's agreement to decide safely. Without it, promotion is an operator calling an API. |
| **You need fine-grained security** | Users, API keys, roles, TLS, mTLS and an audit log all exist and are off until configured. Granularity stops at the index: no document- or field-level security, no OIDC, and mTLS authenticates the transport without mapping a certificate to a user ([SECURITY.md](SECURITY.md)). |
| **You need vector search over many millions of vectors** | `knn` searches an HNSW graph per segment, but the graph is built on one thread and the vectors stay `f32`, so a 768-dimension corpus costs 3 KB a document. A freshly written segment is scanned until its graph lands. [docs/vector-search.md](docs/vector-search.md) has the recall and the timings. |
| **You need a mature ecosystem** | No managed service, no Kibana, no Logstash or Beats, no Stack Overflow answers. There are official clients for TypeScript, Python, Ruby, Go, Rust and Java ([wagonse/wagon-clients](https://github.com/wagonse/wagon-clients)) and nothing else. The source is the documentation. |
| **Postgres or SQLite would do** | If your search is a `WHERE` clause with a text match over a few hundred thousand rows, a second datastore buys you a sync problem and a second thing to be paged about. |

The shape this fits: a few million to a few hundred million documents, on
hardware you would rather not double, answering an API your clients already
speak. Past that the list above starts to bite, and the first one to bite is
write throughput.

---

## What is built, and what is not

[FEATURES.md](FEATURES.md) is the inventory — every feature, every caveat, the
code cited for each, and a [Not implemented](FEATURES.md#not-implemented)
section that is specific rather than apologetic.

The short version of what is there: text and structured search, expression
ranking over live counters, aggregations, collapse, a durable write-ahead log
with crash recovery, sharding with routing, replicas over a shared log, shard
relocation between machines, snapshots, authentication and authorization, TLS
and mTLS, an audit log, request cost limits, a Kubernetes operator, and an
Elasticsearch-compatible subset.

### What was checked on real hardware

Three separate Linux machines, not one laptop with three processes:

- A shard moves between two of them, and a node drains completely.
- 287 acknowledged writes, 287 present after a genuine power cut
  (`az vm stop --skip-shutdown`: no ACPI, no flush). The node recovered
  unattended.
- A clean clone builds on x86-64 Linux from nothing.
- 1,885 tests in the engine workspace, and a differential suite against a real
  OpenSearch.

What that still leaves untested is scale and time: nobody has run this for a
month, and the performance numbers are one machine's.

---

## Wagon and OpenSearch, measured

[docs/comparison.md](docs/comparison.md) is the single source, and the only one
measured with both engines configured the same way. It leads with the metric
Wagon loses on — indexing throughput above four shards, 0.88× at sixteen —
because a comparison that only reports the wins is an advertisement.

---

## Running it

[docs/deployment.md](docs/deployment.md) covers Docker, docker-compose, Helm,
the operator, running several nodes by hand, replicas over a shared log, backup
and restore, what to monitor, and what happens when each piece fails.

Three nodes, briefly:

```bash
wagond --data-dir ./a --addr 0.0.0.0:8080 --node-id a \
      --peer b=http://host-b:8080 --peer c=http://host-c:8080
```

A node that names itself as a peer is refused at startup rather than
misbehaving later.

---

## Migrating from OpenSearch

```bash
curl -s -u "$U:$P" localhost:9200/my-index/_mapping > mapping.json
wagonctl migrate schema mapping.json --name my-index --out schema.json
```

The translator reports what it **dropped** and what it **approximated**,
separately, on standard error. Then move the documents with
`scripts/migrate-from-opensearch.py`, which reads with a scroll, writes with
`_bulk`, verifies the count, and writes nothing to the source. Use `--limit` the
first time.

The whole procedure, including the dual-write cutover and how to know it is
safe: [docs/migration.md](docs/migration.md).

---

## Documentation

| | |
|---|---|
| [FEATURES.md](FEATURES.md) | Complete feature inventory, every caveat attached |
| [docs/queries.md](docs/queries.md) | Every query shape, with its OpenSearch equivalent. Generated from the test suite |
| [docs/design-decisions.md](docs/design-decisions.md) | Every algorithm, why it was chosen, and why each alternative was rejected |
| [docs/architecture.md](docs/architecture.md) | The read path and the write path |
| [docs/comparison.md](docs/comparison.md) | Wagon and OpenSearch, measured the same way, and a correction |
| [docs/benchmarks.md](docs/benchmarks.md) | How the hot paths were found, including the run that had to be thrown out |
| [docs/memory.md](docs/memory.md) | What has to be resident, what does not, and the cap that bounds it |
| [docs/vector-search.md](docs/vector-search.md) | Vector search, with the recall table including its worst case |
| [docs/ranking-phases.md](docs/ranking-phases.md) | Two-phase ranking, and what the rescoring window costs |
| [docs/streaming.md](docs/streaming.md) | Streaming indexes, and the measurement that says not to use one |
| [docs/sharding.md](docs/sharding.md) | What sharding costs, what routing buys, and why they are not the same question |
| [docs/replication.md](docs/replication.md) | What a copy promises, and what it does not |
| [docs/deployment.md](docs/deployment.md) | Docker, Helm, the operator, replication, and every flag |
| [docs/socket-protocol.md](docs/socket-protocol.md) | The optional socket transport: the frame format, and when it is worth a second port |
| [docs/migration.md](docs/migration.md) | Moving an index off OpenSearch |
| [docs/opensearch.md](docs/opensearch.md) | The compatibility layer, feature by feature |
| [docs/sizing.md](docs/sizing.md) | What it costs to run: memory, disk and CPU |
| [docs/throughput.md](docs/throughput.md) | Where the write ceiling is, and the five explanations that were wrong |
| [SECURITY.md](SECURITY.md) | The posture, stated plainly, and where to attack it |
| [docs/faq.md](docs/faq.md) | Short answers |
| [docs/adr/](docs/adr/) | Decision records |
| [examples/](examples/README.md) | Ten worked cases, each runnable, each checked by CI |
| [CHANGELOG.md](CHANGELOG.md) | What each version added, cost, and still does not do |
| [SPEC.md](SPEC.md) | The behavioural contract |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Build, test, verify, benchmark |

---

## How this was built with AI

Most of this code was written with Claude. Of the 252 commits up to 2.0.0, 206
credit it as a co-author, and the first commit is from 11 December 2026. Code
written that fast should be judged by how it is checked, not by how much of it
there is, so the checks are the part to read:

- **Decisions are written down.** [docs/adr/](docs/adr/) and
  [docs/design-decisions.md](docs/design-decisions.md) record what was chosen,
  what was rejected and what later turned out to be wrong.
- **Durability is tested by breaking it.** CI drops every write that was not
  synced ([scripts/power-cut/](scripts/power-cut/)), kills nodes one after
  another, and moves shards while nodes are lost.
- **Compatibility is compared, not assumed.** The same queries run against
  Wagon and a real OpenSearch.
- **Mistakes stay visible.** A benchmark claim of 2.5x was withdrawn, and
  [docs/comparison.md](docs/comparison.md) says why.

None of that replaces production use, which Wagon does not have yet.

---

## Contributing

Issues marked [good first issue](https://github.com/wagonse/wagon/labels/good%20first%20issue)
are scoped and have a pointer to where in the code to start. The
[retrieval milestone](https://github.com/wagonse/wagon/milestone/1) holds
the larger pieces — vector search, phased ranking, grouping — each with the
open design questions written down rather than decided in advance.

[CONTRIBUTING.md](CONTRIBUTING.md) has the build, test and benchmark commands.

---

## Related

- [wagonse/wagon-clients](https://github.com/wagonse/wagon-clients) — official TypeScript, Python, Ruby, Go, Rust and Java clients
- [Tantivy](https://github.com/quickwit-oss/tantivy) — the index Wagon is built on

## Licence

Apache 2.0. See [LICENSE](LICENSE).
