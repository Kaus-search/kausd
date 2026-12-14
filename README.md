# Kaus

**A search engine for ranked feeds, where the numbers change more often than the
documents.**

Kaus (`kausd`) is a Tantivy-based search engine in Rust with an
Elasticsearch-compatible HTTP surface. It does two things the Elasticsearch
family does not do cheaply: it updates counters **in place**, without
reindexing the document, and it lets you write ranking as a **compiled
expression** over fast fields, live counters and per-request parameters rather
than as a scripting plugin.

```bash
docker compose up        # kausd on :8080, demo corpus loaded, dashboard included
```

**It is not a drop-in replacement for OpenSearch.** A large part of the API is
there and a differential suite checks 60 query shapes against a real
OpenSearch, but there is no vector search, no highlighting, no suggesters, no
stemming or synonyms, no date-histogram or percentile aggregations, no
`_reindex`, no cross-index `/_search`, and no document- or field-level
security. [What is not built yet](#what-is-not-built-yet) is the specific list.

> **Early.** Version 0.2.0, one author, no production users. Authentication,
> authorization, TLS and request limits all exist and are **off unless
> configured** — an unconfigured `kausd` permits everything to anyone who can
> reach the port. It says so loudly at startup, which is the only reason that
> default is defensible.

---

## Contents

- [Install](#install) · [Try it](#try-it) · [What it does that the others don't](#what-it-does-that-the-others-dont)
- [Is Kaus for you?](#is-kaus-for-you)
- [What is built](#what-is-built) · [What is not built yet](#what-is-not-built-yet)
- [Kaus and OpenSearch, measured](#kaus-and-opensearch-measured)
- [How to run it](#how-to-run-it) · [Migrating from OpenSearch](#migrating-from-opensearch)
- [Documentation](#documentation) · [Build](#build)

---

## Install

**Docker** — nothing to build:

```bash
docker run -p 8080:8080 ghcr.io/kaus-search/kausd:latest
```

**Binary** — one executable, no runtime to provision. Pick your platform from
the [latest release](https://github.com/Kaus-search/kausd/releases/latest):

```bash
tar xzf kaus-*.tar.gz
./kaus-*/kausd --data-dir ./data          # kausd on :8080
```

**The whole demo**, with a corpus already loaded and the dashboard:

```bash
git clone https://github.com/Kaus-search/kausd && cd kausd
docker compose up -d
python3 scripts/demo.py
```

Then open <http://localhost:8080> in a browser for the dashboard. The same
URL serves the API to anything that does not ask for HTML, so `curl` gets
JSON and a browser gets the UI.

That script is the sixty-second version of why this exists. It runs a
product search, re-ranks it by a live `likes` counter, has five thousand
people like one of the results, and runs the same search again — the order
changes and **not one document is rewritten**, which it proves by printing
each document's version before and after.

It is also a test. It exits non-zero if the ranking does not actually
change or if a version moves, and CI runs it, because the one script
certain to be run in front of an audience is the worst possible place for
a claim to quietly stop being true.

**From source** needs a recent stable Rust: `cargo build --release -p kaus-server`.

> An unconfigured `kausd` has no authentication and permits everything to
> anyone who can reach the port. That is fine on your laptop and nowhere
> else — [Security](#security) is the three flags that change it.

## Try it

Everything below is real output from a running server.

**Create an index** from a schema:

```bash
curl -XPUT localhost:8080/v1/indices/posts \
  -H 'content-type: application/json' -d @examples/posts-schema.json
```
```json
{"acknowledged":true,"index":"posts","created":true}
```

**Index a document.** The response carries its version and its offset in the
write log, so you always know what was made durable:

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

## What it does that the others don't

### A like changes the ranking. Nothing is reindexed.

```bash
curl -XPOST localhost:8080/v1/indices/posts/_counters \
  -H 'content-type: application/json' \
  -d '{"id":"p2","ops":[{"kind":"incr","name":"likes","by":100}]}'
```
```json
{"index":"posts","id":"p2","result":"created","offset":2}
```

`created`, because nothing had counted `p2` before; the next bump says
`updated`. Read it back without running a query:

```bash
curl localhost:8080/v1/indices/posts/_counters/p2
```
```json
{"index":"posts","id":"p2","found":true,"counters":{"likes":100}}
```

The same query, scored by an expression over that counter:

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

The document was never rewritten: no read-modify-write, no indexing pipeline,
no commit. A counter is a slot in a column, mutated in place. On the benchmark
corpus a counter bump costs **0.06 ms at p50 and sustains 13,354 ops/s**,
against 0.40 ms and 2,247 ops/s for the equivalent OpenSearch scripted update,
which has to read, merge and reindex the whole document
([docs/benchmarks.md](docs/benchmarks.md)).

That is the pitch. If your ranking depends on numbers that change far more
often than your documents do, everything else is downstream of it.

### Ranking is configuration, not a plugin

The expression compiles once per query and is evaluated per candidate document
over fast fields, live counters and per-request parameters:

```
score() * saturation(counter("likes"), 50)
       * exp(-0.000000005 * (now() - field("created_at")))
       * (contains(param("followed_ids"), field("author_id")) ? 1.5 : 1.0)
```

Register it under a name and clients call the name, so a ranking change ships
by re-registering a template rather than by releasing every client:

```bash
PUT /v1/q/home_feed              # filters + ranking + collapse + sort
GET /v1/q/home_feed?user_id=42
```

### Aggregations are exact

`cardinality` is a real distinct count, not a sketch. That is affordable
because the aggregation runs over one shard's complete view; it is also the
guarantee that makes merging aggregations across shards hard, which is why a
scattered search refuses them ([ADR 0002](docs/adr/0002-sharding-feasibility.md)).

### Indic text tokenises correctly

UAX #29 word segmentation, so Telugu, Hindi, Tamil, Kannada and Malayalam break
at word boundaries instead of fracturing at vowel signs and viramas — the
failure that quietly corrupts highlighting elsewhere.

---

## Is Kaus for you?

**Use it when** your ranking depends on fast-moving counters, your corpus fits
comfortably in the memory of the machines you are willing to buy, and you would
rather operate one binary than a cluster.

**Do not use it when** any one of these is true — each is disqualifying on its
own:

| | |
|---|---|
| **Your index will not fit in memory** | The document store keeps an in-heap entry per document, so resident memory grows with document count whatever the index size. The largest measured run is 2,000,000 documents at about 1,094 MB ([docs/sizing.md](docs/sizing.md)); beyond that the RAM line is a straight extrapolation from two points, and nobody has run Kaus with an index larger than memory. |
| **You need a cluster that grows by a number going up** | An index can name the node holding each shard, and requests are forwarded and scattered correctly. But placement is written by hand in the schema, nothing rebalances, and nothing moves a shard's data to a node newly named for it. Growing a cluster is a reindex. |
| **You need automatic failover outside Kubernetes** | The Kubernetes operator does promote a copy when a leader's pod goes, borrowing etcd's agreement to decide safely. Without it, promotion is an operator calling an API. |
| **You need fine-grained security** | Users, API keys, roles and TLS exist and are off until configured. Granularity stops at the index: no document- or field-level security, no mTLS, no OIDC, no audit log ([SECURITY.md](SECURITY.md)). |
| **You need vector search, highlighting or rich aggregations** | None of them exist. See [What is not built yet](#what-is-not-built-yet). |
| **You need a mature ecosystem** | No managed service, no Kibana, no Logstash or Beats, no Stack Overflow answers. There are official clients for TypeScript, Python and Ruby ([Kaus-search/kaus-clients](https://github.com/Kaus-search/kaus-clients)) and nothing else. The source is the documentation. |
| **Postgres or SQLite would do** | If your search is a `WHERE` clause with a text match over a few hundred thousand rows, a second datastore buys you a sync problem and a second thing to be paged about. |

**Vespa** is the honest comparison: it genuinely does all of this at much
larger scale, and is a much larger system to adopt. If you need Vespa, use
Vespa.

---

## What is built

### Indexing and the write-ahead log

Every mutation — a document, a counter bump, a delete — becomes an event in an
ordered log with a monotonic offset, made durable there, and applied by exactly
one writer per shard. Nothing in the engine needs retry-on-conflict, because
nothing else writes.

The log is a directory of segment files, each record CRC-checked. A crash
mid-append leaves a partial record; boot detects it by its checksum, truncates
to the last good record, and continues. Replay is idempotent on the offset, so
re-applying an event after a crash cannot double-count a counter.

`--wal-sync` picks the durability: `always` (fsync per append — a batch costs
one device flush, not one per document), `interval` (the default: a bounded
window of loss on a power cut, nothing lost on a process crash), or `never`.

Writes are visible after a commit, every `--commit-interval-ms` (1000 ms by
default) or forced with `?refresh=true`; readers never block and never see a
half-commit. `--write-streams` gives one index several logs and writers, chosen
by hashing the document id, so writes to different documents stop queueing
behind each other.

Three stores per index, kept separate because their update costs are
incompatible: the Tantivy index (rewrite the document, visible at the next
commit), the counter store (mutate a slot in place, visible immediately) and
the document store (replace one versioned record, visible immediately).
[docs/architecture.md](docs/architecture.md) has the read and write paths.

### Querying and the DSL

**Text** — match, multi-match with per-field boosts, phrase, phrase-prefix
(search-as-you-type), prefix, fuzzy with length-tiered edit distance, regexp,
wildcard, and case-insensitive variants.
**Structure** — term, terms, range, exists, boolean with
`minimum_should_match`, constant-score filters.
**Ranking** — `script_score` and `script_filter` over the expression language,
rank features (`saturation`, `log_feature`, `sigmoid`, `linear`), custom sort
keys on `_score`, any declared fast field, or `_expr`.
**Grouping** — collapse by a field, with inner hits.
**Documents** — upsert, field-level update, create-if-absent, compare-and-set
on a version, get/mget, read-your-writes.
**Paging** — `search_after` cursors, signed and refused once the index commits
underneath them; `scroll` on a pinned point-in-time reader.

Every shape with its OpenSearch equivalent beside it:
[docs/queries.md](docs/queries.md), generated from the suite CI runs.

### Aggregations

`terms`, `range`, `cardinality` (exact), `value_count`, `stats` (and
`min`/`max`/`avg`/`sum`, which map onto it), and `filter`. Sub-aggregations
nest only under `filter`. There is no `date_histogram`, no `histogram` and no
`percentiles`.

### Sharding and routing

An index declares `shards: N` and optionally a `routing_field`. That opens N
complete Tantivy indices in one process, each with its own writer, doc store,
counters and snapshotter. `shards: 1`, the default, is the unsharded engine
unchanged.

A document's shard is `FNV-1a(routing key) mod N`, where the routing key is the
`routing_field` value or the document's id. A search with `?routing=` goes to
the one shard that can hold its answers and costs what an unsharded search
costs. A search without one asks every shard and merges.

Routing is what makes sharding worth having: at 16 shards in one process, a
routed search runs at 11.3x the unsharded throughput while a scattered one runs
at 0.52x. Against the tenant filter an application would otherwise write — same
documents returned, asserted by the test before any timing — routed sharding
measures 125,917 queries/s against 5,777. [docs/sharding.md](docs/sharding.md)
has the tables, and the two measurements that were wrong before them.

`shards` and `routing_field` are part of the on-disk layout. Changing either
means reindexing.

### Scatter-gather across nodes

An index's `shard_nodes` names the node holding each shard; each node starts
with `--node-id` and a `--peer id=url` for every other, and opens only the
shards named for it.

A request carrying a routing key can arrive anywhere: one that routes elsewhere
is forwarded to the node that holds the shard, **one hop and never two**, and
the answer comes back unchanged. A bulk request is sorted by node and each
node's share sent once, all in flight together.

A search with no routing key makes the node it reached the coordinator:

| Query parameter | Default | What it decides |
|---|---|---|
| `search_type` | `dfs_query_then_fetch` | The default makes a statistics round trip first — every node reports the document frequencies of the query's terms, those are summed, and the second trip hands every node the same totals to score against. `query_then_fetch` skips it and lets each node score against what it holds, which is Elasticsearch's default. |
| `allow_partial_search_results` | `false` | Whether to answer at all when a node does not reply and no copy of its shards answers either. Elasticsearch defaults this to `true`; Kaus refuses, because a search quietly missing a node's documents is a 200 carrying a wrong answer the caller cannot detect. |

Both the native `/v1/indices/{index}/_search` and the Elasticsearch-compatible
`/{index}/_search` scatter, and read those two parameters through one shared
function so they cannot drift apart.

Aggregations, collapse, an explicit sort, cursors and scroll need a routing
key. None can be merged correctly from each shard's finished results, and the
error says so.

### Replication and failover

Two independent mechanisms.

**A copy of each shard.** `shard_nodes` can list several nodes per shard: the
first leads it, the rest follow. The leader ships a write to every copy
*before* answering the client, so a write that has been acknowledged is on
every copy that was reachable. Reads go to the leader while it answers and to a
copy when it does not. The protocol is "send the log from where you are", and
the copy answers with the offset it wants next — one shape covering the steady
state, a copy that missed a push, and a copy that just restarted.

**A shared log.** With `--kafka-brokers`, each index's log is a
Kafka/Redpanda topic with exactly one partition. One node leads and appends;
followers (`--follower`) consume the same partition and apply what they find.
Roles change at runtime through `PUT /v1/_cluster/role`. A promoted node claims
an **epoch** — the log's end offset, paired with its node id — and every node
drops an event carrying an older one, so a deposed leader's writes are rejected
everywhere without anyone having to reach it.

**Promotion.** `POST /v1/_cluster/promote` takes over the shards of an index
whose leader is gone. It probes the current leader first and refuses with 409
while it answers, unless the caller passes `"force": true`. It rewrites
`shard_nodes`, rotating the new leader to the front, and pushes the new
placement to every reachable peer. **In Kubernetes the operator calls it**,
having decided a pod is gone — safe to decide because it is leader-elected
through the API server and so borrows etcd's agreement. Outside Kubernetes,
nothing calls it on its own.

[docs/replication.md](docs/replication.md) and
[docs/design-decisions.md](docs/design-decisions.md#replication) go through
both, including what epoch fencing does and does not protect.

### Snapshots and restore

Snapshot repositories in OpenSearch's shape, to a filesystem or to S3 (or
anything speaking the S3 API):

```bash
curl -XPUT localhost:8080/v1/_snapshot/backups \
  -d '{"type":"s3","settings":{"bucket":"my-bucket","base_path":"kaus"}}'
curl -XPUT  localhost:8080/v1/_snapshot/backups/nightly
curl -XPOST localhost:8080/v1/_snapshot/backups/nightly/_restore -d '{"indices":["posts"]}'
```

Credentials come from the environment the way every other AWS client reads
them; the API refuses `access_key`/`secret_key` in the repository body rather
than storing them.

All three stores are frozen together under the apply gate, with the log
checkpoint read inside the same critical section, so a snapshot's offset is
provably the one matching the files. A crash mid-snapshot leaves the previous
snapshot untouched and nothing half-written — a local snapshot becomes visible
by one `rename`, and a remote one by uploading `CHECKPOINT.json` last.

One call backs up or restores across the cluster: the node you ask passes it to
the nodes the placement names. A restore **will not restore over an index that
already exists**, so rolling an index back is two steps — restore under another
name and move the alias, or delete and restore.

Backing up the volume also works: the data directory is exactly what `kausd`
recovers from after an unclean stop, and recovery is the normal boot path.

### Authentication, authorization and TLS

`--auth-file` names a JSON file of users, API keys and roles. Passwords are
hashed with argon2id; API keys with SHA-256, because a key is already 256 bits
of OS randomness and argon2 on every request would put a ceiling of a few
hundred requests a second on the whole server. Roles take Elasticsearch's shape
— cluster privileges, index privileges over name patterns.

The check is one middleware in front of every route, not a line in each
handler. A test reads the router's source and asserts every registered path
reaches an arm in the permissions table, so adding a route and forgetting the
permissions fails the build.

A verified credential is cached for 60 seconds, which is why turning
authentication on costs Kaus about 5% of its query throughput. Too many
concurrent argon2 verifications answer **429**, not 401 — a flood of distinct
wrong passwords is otherwise an efficient way to use up every core.

`--anonymous-role` gives unauthenticated callers a named role; the usual use is
a read-only one for a dashboard that cannot hold a secret. `--tls-cert` and
`--tls-key` serve HTTPS directly; both files are read and checked at startup,
so a wrong path stops the server rather than failing every connection later.
`/healthz` and `/readyz` answer either way, because a probe cannot present
credentials and a 401 there takes the pod down.

Make the credentials file with `kausd hash-password` and
`kausd generate-api-key`. Both read from standard input, never from an
argument, because an argument is visible in `ps`.

**Rotating a credential is `kill -HUP`**, not a restart. The file is read
again, validated whole, and swapped in atomically; the 60-second verification
cache is emptied at the same moment, so a password that changed or a role
that was withdrawn stops working immediately rather than when the cache
expires. A file that does not parse leaves the running credentials exactly as
they were and says so at `error` — a half-written file caught by a signal
must not be able to disarm a node or lock everyone out. Nothing watches the
file: on Kubernetes a rotated Secret needs `kubectl exec -- kill -HUP 1` or a
sidecar that signals, which is also where the knowledge of how that file is
written belongs.

**`--audit-log <path>`** writes one JSON line per authorization decision —
`ts`, `principal`, `principal_kind`, `action`, `index`, `decision` and, on a
refusal, `reason`. `-` writes them to stdout instead. It is its own sink
because the ordinary log's filter can be changed at runtime by a request, and
an audit record that a caller can switch off is not one. Off by default: it
costs about 6 µs per request, measured at 2.8% of throughput against
`/_cluster/health` and far less than that against a search. No password, no
API key and no `Authorization` header ever reaches it, not even truncated.

**`--tls-client-ca <bundle>`** turns on mTLS: the handshake refuses any
client whose certificate none of the authorities in the bundle signed.
`--tls-client-auth optional` verifies a certificate when one is offered and
still admits a client that offers none, for rolling the change out. The
bundle is read and checked at startup like the rest. A certificate is a gate
on the connection and not a login — the identity is still the credential in
the header. Without the flag nothing changes: no client authentication, as
before.

### Rate and cost limits

**Cost limits** check the *shape* of a request before any of it runs: `size`,
`from`, clause count (1,024), nesting depth, `terms` values, aggregation
buckets (65,536), inner hits, pattern length and sort keys. A deadline is not
enough for this — it ends the request after the memory has already been taken.
The numbers are Lucene's and Elasticsearch's where they have one, so a working
query does not find a lower ceiling here. `--max-search-size`, `--max-clauses`
and `--max-agg-buckets` move them; `--no-cost-limits` removes them all.

**A deadline** still applies during the search: `timeout_ms` on the request, or
`--search-timeout-ms` (5,000). Past it, collection stops and the response comes
back with `timed_out: true` and whatever was collected.

**A rate limit** per caller, off unless `--rate-limit-rps` is set. A token
bucket, with `--rate-limit-burst` for what accumulates while a caller is quiet.
The caller is the authenticated user or API key rather than the address,
because behind a load balancer every request arrives from one address.

What none of this bounds is a query that is within every limit and still
expensive. Resource exhaustion through expensive-but-valid queries is bounded,
not solved ([SECURITY.md](SECURITY.md)).

### The Elasticsearch-compatible surface

On the same port, alongside `/v1`. `GET /` reports
`{"version": {"distribution": "kaus", "number": "7.10.2"}}`, which is what makes
7.x-era clients proceed. That `number` is the API generation Kaus implements,
not Kaus's own version; a native client asks `GET /v1`, which answers with the
name, the Kaus version and the API generation and needs no credentials.

| | |
|---|---|
| Index lifecycle | `PUT`/`GET`/`HEAD`/`DELETE /{index}`, `GET`/`PUT /{index}/_mapping` and `_mappings`, `GET`/`PUT /{index}/_settings` |
| Writes | `POST /_bulk`, `POST /{index}/_bulk`, `GET`/`PUT`/`POST`/`DELETE /{index}/_doc/{id}`, `POST /{index}/_doc`, `POST /{index}/_update/{id}`, `POST /{index}/_delete_by_query`, `POST /{index}/_refresh`, `POST /{index}/_flush` |
| Reads | `POST`/`GET /{index}/_search`, `POST`/`GET /{index}/_count`, `POST`/`GET /_search/scroll`, `DELETE /_search/scroll[/{id}]` |
| Aliases | `GET /_alias`, `GET`/`HEAD /_alias/{name}`, `POST /_aliases`, `GET /{index}/_alias` |
| Templates and rollover | `GET /_index_template`, `PUT`/`GET`/`DELETE /_index_template/{name}`, `POST /{index}/_rollover[/{new_index}]` |
| Cluster | `GET /_cluster/health[/{index}]` |

`PUT /{index}` accepts an OpenSearch mapping and translates it, reporting what
it dropped and what it approximated in a `kaus_notes` array on the response.
`PUT /{index}/_mapping` adds genuinely new fields to an index that exists;
redefining an existing field is refused.

`POST`/`GET /_search` with no index is registered and always refuses, naming
the indices that exist. Kaus searches one index at a time, and quietly
searching only the first would be a wrong answer rather than a missing feature.

### `_cat` and metrics

`GET /_cat/health`, `/_cat/indices`, `/_cat/shards` and `/_cat/nodes`.
`_cat/nodes` enumerates the statically configured peers and live-probes each.

Prometheus at `/metrics`: `kaus_http_requests_total`,
`kaus_http_request_duration_seconds`, `kaus_searches_total`,
`kaus_search_duration_seconds`, `kaus_search_timeouts_total`,
`kaus_writes_total`, `kaus_auth_failures_total`, `kaus_fenced_writes_total`
(writes a superseded leader appended to the log and nobody will apply — any
non-zero value is data a client was told it could not have). There are
`tracing` spans but
no OTLP exporter. `/healthz` is liveness; `/readyz` stays red until recovery
has finished, so a client cannot observe a half-recovered node. The log filter
changes at runtime through `PUT /v1/_logging`.

### The Kubernetes operator

`operator/`, a separate cargo project. It watches `KausCluster` (group
`kaus.sh`, version `v1alpha1`, namespaced, with a `status` subresource) and
reconciles each into a ConfigMap, a ServiceAccount, a ClusterIP Service, a
headless Service and a StatefulSet, by server-side apply. It runs two replicas
behind a `coordination.k8s.io/v1` Lease, so at most one is deciding anything at
a time.

It also reconciles `spec.indices`, sending `PUT /v1/indices/{name}` to every
serving replica, and — the part that matters — it **promotes a shard's copy
when the pod leading it is gone**, through `POST /v1/_cluster/promote`. The
decision blocks entirely on anything it cannot establish: pods it could not
list, a placement the CRD and the engine disagree about, a pod it cannot date.
A late promotion costs a writer some errors; a wrong one costs a cluster its
writes. It never sends `force`.

### The dashboard

Served at `/` unless `--dashboard=false`: a search explorer, a ranking
playground that diffs two expressions and shows how each document moved, an
analyzer view and a counters view. No build step, no network.

![The counters view: a counter bump changes the score with no reindex](docs/images/dashboard-counters.png)

---

## What is not built yet

Specific, because "early" on its own is useless. Each of these was checked
against the code for this list.

### Cluster

- ~~Nothing moves a shard's data.~~ **One shard at a time now does, and
  writes to its index stop while it does.**
  `POST /v1/indices/{index}/_schema` with
  `{"op":"relocate","shard":2,"from":"a","to":"b"}` takes a consistent
  snapshot of the shard on `a`, has `b` pull it file by file and check each
  one against a manifest of lengths and SHA-256 digests, and only then
  changes `shard_nodes` — target first, so a reader never sees a shard with
  no copy. Writes to that index on `a` are refused with `409 not_leader`
  from the first step to the last, saying which move holds it; a write is
  never taken and then dropped. That is a **cold** move, deliberately: a
  live one needs the tail of the log replayed after the snapshot, and a
  lost tail looks exactly like a successful move. **What is still missing**:
  nothing moves a *replica* copy (only the one that leads a shard), nothing
  moves more than one shard per call, nothing decides on its own that a
  shard should move — so there is still no rebalancer, only the operation a
  rebalancer would call. A node whose last shard of an index leaves deletes
  that index locally, which is what draining means; a node that keeps other
  shards leaves the moved shard's files on disk for an operator to remove.
- **No dynamic node discovery.** Peers are static `--peer id=url` flags,
  checked when an index opens. There is no gossip, no membership protocol and
  no registration. `_cat/nodes` lists the configuration and probes it.
- **The shard count cannot be changed** on an index that has data. It and
  `routing_field` decide where every document lives, so changing either is a
  reindex. Opening an index under a different shard count is refused rather
  than guessed at.
- **No automatic failover outside Kubernetes.** The operator promotes; nothing
  else does. Reads fail over to a copy on their own, but writes to a shard
  whose leader is gone are refused until something calls the promote API.
- **No resync of a demoted leader's divergent writes.** A fenced event is
  dropped by every applier — no dead-letter stream, no divergence log, no
  reconciliation pass. What is no longer true is that it happens silently:
  a deposed leader now answers `409 not_leader` rather than 201, naming both
  epochs and telling the client to retry against the current leader, and each
  loss is logged at `warn` with the offset and counted by
  `kaus_fenced_writes_total{index}`. The record is still in the log and still
  unrecoverable through Kaus — it has to be replayed from the log by hand —
  but nothing is lost without the client and the operator both being told.
- ~~Index creation propagates only on the native route.~~ **Fixed.** Both
  `PUT /v1/indices/{index}` and the Elasticsearch-compatible `PUT /{index}`
  now go through one function, forwarding to every node the placement names
  and failing the whole create if one cannot be reached. They were two
  implementations, which is exactly how they came to disagree.

### Query surface

- **Aggregations, collapse, an explicit sort, cursors and scroll need a routing
  key.** None can be merged correctly from each shard's finished results, and
  returning a plausible wrong number is the worst outcome available.
- **No cross-index search.** `/_search` with no index refuses and names the
  indices there are. No `_msearch`, no wildcard index patterns.
- **Narrow aggregations.** No `date_histogram`, no `histogram`, no
  `percentiles`, no `filters` (plural). Sub-aggregations nest only under
  `filter`.
- **No vector or kNN search, no highlighting, no suggesters**, and no stemming,
  stop words or synonyms in the analysers.
- **Query types refused by name**: `nested`, `knn`, `more_like_this`, `span_*`,
  `geo_*`. Painless is supported for scoring scripts only — loops, `try` and
  `throw` are rejected.
- **Field types that cannot be represented**: `geo_point`, `geo_shape`, `ip`,
  `dense_vector`/`knn_vector`, nested objects, range types. The mapping
  translator returns them as a structured list rather than guessing.

### Security

- **No document-level or field-level security.** A role grants or refuses a
  whole index. A request whose index set the path does not pin down — `/_search`
  with no index, `/_bulk` whose lines name their own — is refused rather than
  filtered down to what the caller may see.
- **A client certificate is not an identity, and there is no OIDC.**
  `--tls-client-ca` turns on mTLS: the handshake refuses any client whose
  certificate no authority in the bundle signed, and `--tls-client-auth
  optional` relaxes that to "verified when offered" while a fleet is being
  rolled over. What it is not is a *login*. The certificate gates the
  connection; the caller is still the password or API key in the
  `Authorization` header, and the roles are still the ones in the credentials
  file. Mapping a certificate's subject onto a user is **not implemented**:
  the identity is built from the `Authorization` header in one middleware,
  and the peer certificate does not reach it, because the per-connection
  service is created before the handshake runs. Doing it properly also means
  deciding what a subject may claim — a private CA that can mint a
  certificate for any name must not thereby be able to mint users — so it is
  a design with a decision in it rather than a wiring job. Unset, the
  default, the TLS config is built with `with_no_client_auth()` exactly as
  before.
- **The audit log covers the authorization decision, not the request.**
  `--audit-log` writes one JSON line per decision — who, which index, what
  verb, allow or deny, when — to a file of its own, or to stdout with `-`.
  Off by default; it costs about 6 µs a request, which measured 2.8% of
  throughput on `/_cluster/health`, the cheapest endpoint this server has,
  and is in the noise of a search. It is a second sink rather than a line in
  the ordinary log because `--log-level` and `PUT /v1/_logging` change what
  that log emits, at runtime, from a request — a record an authenticated
  caller can switch off is not evidence. What the record does **not** carry
  is the peer address, the HTTP method or the path: the audit hook sits at
  the authorization check, which is given the privilege and the index and not
  the request. Authentication failures still carry the address in the
  ordinary `warn` line. And auditing needs `--auth-file`: with no credentials
  file there is no identity to attribute anything to, so the flag is refused
  rather than producing a file that names nobody.
- **Credentials reload on SIGHUP, and only on SIGHUP.** The set lives behind
  an `ArcSwap`, so `kill -HUP` re-reads the file and swaps it in without a
  restart, and the verification cache is emptied with it so that a changed
  password or a withdrawn role takes effect at once rather than after 60
  seconds. A file that does not parse, or that no longer defines an
  `--anonymous-role`, is rejected whole: the node logs at `error` and keeps
  the credentials it had, never ending up with none. Nothing *watches* the
  file, which matters on Kubernetes: a rotated Secret is picked up by
  `kubectl exec -- kill -HUP 1` or by a sidecar that signals, not on its own.
- **Nothing authenticates a node.** The internal endpoints check the caller's
  own credentials, so a coordinator can never grant more than the caller had —
  but anything that can reach the port and hold a valid credential can pose as
  a peer.
- **No per-index or global rate limit**, and nothing weighs an expensive
  request more heavily than a cheap one.

### Data lifecycle

- **No index lifecycle management.** `_rollover` is a single request/response
  call that evaluates conditions from the body, once, against the index as it
  is right then. Nothing stores a policy, nothing re-evaluates one, there are no
  hot/warm tiers and nothing deletes an old index.
- **No reindex API.** Moving to a schema that is not a pure addition is
  create-and-reload, though aliases make the cutover invisible to clients.
- **A field cannot be changed or removed**, and adding one needs a
  single-shard index: the rebuild swaps one staging directory over the live
  one, which on a sharded index holds every shard.
- **Loading an OpenSearch snapshot is not possible and not planned.** Those
  hold Lucene codec files Tantivy cannot read. Move an index by translating the
  mapping and bulk-loading; see [docs/migration.md](docs/migration.md).
- **A restore will not restore over an index that already exists.**
- **Nothing prunes a snapshot repository.** Backups in a repository grow until
  something outside kausd removes them: a bucket lifecycle rule, or
  `DELETE /v1/_snapshot/{repo}/{name}`. `retain` on a repository is *refused*
  rather than recorded — backups there are named by hand, so there is no
  reliable order to count down, and each node prunes its own shards with no
  agreement about which backup is oldest. `--snapshot-retain` bounds only the
  *local* snapshots, where the ids are generated and one node owns them.
- **An index larger than memory is untested.** The largest measured run is
  2,000,000 documents at about 1,094 MB. The doc store keeps an in-heap entry
  per document, so resident memory scales with document count regardless of
  index size; only bodies spill to disk.

### Operations

- **No OTLP or distributed-tracing export.** Spans reach stdout and Prometheus.
- **No request cache.** Every request is computed.
- **No published images.** CI builds both Docker images and does not push them:
  `ghcr.io/kaus-search/kausd` is referenced by the chart, the CRD default and
  the examples, but nothing publishes it. Build it yourself.
- **The operator models no shards.** It renders a StatefulSet of interchangeable
  replicas and has no model of `shard_nodes`, so an index spread across named
  nodes is configured by hand and the operator will not notice if the placement
  and the StatefulSet disagree. There is no admission webhook: a `KausCluster`
  that cannot work is rejected by the controller writing a condition.

Feature by feature, with the code cited:
[FEATURES.md](FEATURES.md#not-implemented).

---

## Kaus and OpenSearch, measured

[docs/comparison.md](docs/comparison.md) is the single source for this, and the
only one that has been measured with both engines configured the same way. The
short version, at **16 shards with security on for both** — the configuration
anyone actually runs:

| | Kaus | OpenSearch 2.17.1 | |
|---|---:|---:|---|
| Queries | **10,475/s** | 6,110/s | **1.7x** |
| p95 latency | **7.2 ms** | 16.3 ms | **2.3x better** |
| Memory | **472 MB** | 2,672 MB | **5.7x less** |
| Indexing | 42,556/s | **48,114/s** | 0.88x — OpenSearch wins |
| Cost of turning security on | −0% index, −5% query | −16% index, −11% query | |

**Change the shard count and the result changes sides, and no setting of it
wins everything.** Kaus uses 5.7–6.7x less memory and has the better p95 at
every shard count measured. Beyond that it is a trade: at 4 shards it indexes
19% faster and queries 4–8% slower; at 8 and 16 shards it queries 1.5–1.7x
faster and indexes 13–16% slower.

The indexing side has a known cause. Kaus makes documents searchable by
committing the shard's Tantivy index, and a Tantivy commit is durable — it
fsyncs. OpenSearch splits that in two: a refresh makes documents visible
without an fsync, a flush makes them durable and happens rarely. So Kaus pays
a durable commit per shard per second where OpenSearch pays a cheap one, and
its indexing falls as shards multiply while OpenSearch's stays flat. Raising
`commit_interval_ms` from 1s to 60s at sixteen shards recovers +21%, which is
almost the whole gap. Closing it properly means separating visible from
durable in the index layer, and the test that would prove that safe against
power loss does not exist yet — see
[docs/comparison.md](docs/comparison.md) for what was measured and what was
ruled out.

That page also records a **correction**: an earlier claim of 2.5x OpenSearch's
query throughput came from a harness that gave Kaus 16 shards with a routing
key and gave OpenSearch one shard and no routing. The engines were not doing
the same work. The honest figure against a fairly configured OpenSearch is
1.7x. The withdrawn claim is still in [CHANGELOG.md](CHANGELOG.md) under 0.2,
marked as superseded, because deleting it would hide that it was published.

What the comparison does **not** measure: replication (one copy on each side),
recovery, an index that exceeds memory, query breadth beyond seven shapes, or a
cluster under failure. Every one of those is a place where OpenSearch may well
be ahead.

**BM25 scores will differ.** Kaus computes IDF over the whole collection — over
one copy when unsharded, and over statistics summed from every shard when
sharded, which is why sharding Kaus does not change its scores. OpenSearch
computes IDF per shard by default. Rank order is close; absolute scores are
not. Anything that tiers results by absolute score — a `min_score`, a relevance
threshold, `if (score > 4.2)` — needs re-tuning. This is the first thing to
check when a migrated query looks wrong.

---

## How to run it

Every option. [docs/deployment.md](docs/deployment.md) documents all 36 server
flags; each has a `KAUS_*` environment variable twin, so the same binary is
configured identically from a shell, a systemd unit and a Kubernetes manifest.

### A single binary

```bash
cargo build --release --bin kausd
./target/release/kausd --data-dir /var/lib/kaus --addr 0.0.0.0:8080
```

That is a complete, durable, single-node search engine with the dashboard on
`/` — and with **no authentication**, which it tells you at startup. A
production-shaped invocation:

```bash
kausd \
  --data-dir /var/lib/kaus \
  --addr 0.0.0.0:8080 \
  --wal-sync always \
  --commit-interval-ms 1000 \
  --snapshot-interval-s 300 \
  --auth-file /etc/kaus/credentials.json \
  --tls-cert /etc/kaus/tls.crt --tls-key /etc/kaus/tls.key \
  --rate-limit-rps 200 \
  --search-timeout-ms 5000 \
  --shutdown-grace-ms 10000 \
  --log-format json
```

The two credential helpers are subcommands of the server:

```bash
printf 'my-password' | kausd hash-password        # argon2 hash for the file
kausd generate-api-key my-client                  # secret on stdout, entry on stderr
```

`kausctl` is a CLI over the same API: `index`, `doc`, `bulk`, `search`,
`count`, `analyze`, `query`, `health`, `snapshot`, and `migrate schema`. It
does not cover repositories, restore, roles or credentials — those are HTTP
calls.

### Docker

CI builds the image and does not push it, so build it:

```bash
docker build -t kaus:dev .
docker run --rm -p 8080:8080 -v kaus-data:/var/lib/kaus kaus:dev \
  --auth-file /etc/kaus/credentials.json
```

A two-stage build on `rust:1.100-bookworm` onto `debian:bookworm-slim`,
carrying `kausd`, `kausctl`, `ca-certificates` and `curl` (which is there only
for the healthcheck, and is the one reason the image is not distroless). It
runs as uid/gid 65532, `EXPOSE 8080`, `VOLUME /var/lib/kaus`, `ENTRYPOINT
kausd` with no `CMD`, so flags go on the end of `docker run`. Its baked-in
defaults differ from the binary's in two places: `KAUS_LOG_FORMAT=json` and
`KAUS_SNAPSHOT_INTERVAL_S=900`.

The `HEALTHCHECK` hits `/healthz`, not `/readyz`, deliberately: it is liveness.

### docker-compose

```bash
docker compose up
```

One service, no Kafka, no second node — "there is no second service here
because there is nothing for it to do". It builds the image, runs it on
`:8080`, mounts `./deploy/seed` read-only and loads `demo.json`: a 60-document
multilingual corpus across two indices. The container is `read_only: true` with
a tmpfs `/tmp`, `no-new-privileges`, and a 120-second stop grace period.

**The seed is re-applied on every boot.** Indices that exist are left alone,
but documents and counter ops are re-applied, bumping versions and appending to
the log. It is for demos and schema bootstrapping, not for loading real data.

### Kubernetes, with the Helm chart

```sh
helm install kaus deploy/helm/kaus \
  --namespace search --create-namespace \
  --set persistence.size=100Gi \
  --set persistence.storageClass=gp3
```

A StatefulSet with `volumeClaimTemplates`, a ClusterIP Service, a headless
Service with `publishNotReadyAddresses: true`, a ConfigMap, a ServiceAccount
with no token mounted, an optional ServiceMonitor, an HPA that is off by
default, and a PodDisruptionBudget only when `replicas > 1` — at one replica a
`minAvailable: 1` PDB makes every node drain hang forever. Non-root, read-only
root filesystem, all capabilities dropped, `seccompProfile: RuntimeDefault`.
There is **no Ingress template**, on purpose.

The chart fails at template time rather than at runtime on configurations that
cannot work — most usefully, `replicaCount > 1` with `replication.enabled:
false`, because each replica would open its own private write log and they
would diverge on the first write. With `replication.enabled` and
`replication.brokers` set, pod 0 leads and the rest get `KAUS_FOLLOWER=true`.

### Kubernetes, with the operator

```sh
kubectl apply -k operator
```

That installs the CRD, the `kaus-system` namespace, RBAC and the controller.
Then:

```yaml
apiVersion: kaus.sh/v1alpha1
kind: KausCluster
metadata:
  name: demo
  namespace: search
spec:
  replicas: 1
  image: ghcr.io/kaus-search/kausd
  version: "0.1.0"
  storage:
    size: 20Gi
  resources:
    requests: {cpu: "1", memory: 2Gi}
    limits: {memory: 4Gi}
  config:
    commitIntervalMs: 1000
    snapshotIntervalS: 300
    walSync: interval
    logLevel: info
    logFormat: json
  snapshot:
    enabled: true
    intervalSeconds: 300
    retain: 3
```

`spec.indices` declares schemas the operator keeps applied; note that `schema`
is a **JSON string**, not an object, because the CRD is structural:

```yaml
  indices:
    - name: products
      schema: |
        {"fields": [{"name": "id", "type": "keyword", "stored": true},
                    {"name": "title", "type": "text", "analyzer": "standard"}],
         "counters": ["views", "likes"]}
```

Reconciling an index sends `PUT /v1/indices/{name}` to every serving replica.
An identical schema is a no-op; a different one gets a 409 from `kausd`, and
the operator stops and reports `IndicesReconciled=False` rather than retrying.
The `version` field and the chart's `appVersion` both still say `0.1.0` while
the workspace is at `0.2.0` — check before you pin.

### Several nodes by hand

Put the placement in the schema, so every node reads the same answer:

```json
{
  "name": "posts",
  "shards": 4,
  "routing_field": "tenant",
  "shard_nodes": [["a", "b"], ["a", "b"], ["b", "a"], ["b", "a"]]
}
```

Four shards, two copies each, two nodes: `a` leads 0 and 1 and holds copies of
2 and 3; `b` is the mirror image. The older one-node-per-shard form
(`["a","a","b","b"]`) still works and means one copy. Every shard must have the
same number of copies and no node may appear twice in one shard, or the index
is refused at creation rather than half-placed.

Then:

```bash
kausd --node-id a --peer b=http://10.0.0.2:8080 --data-dir /var/lib/kaus
kausd --node-id b --peer a=http://10.0.0.1:8080 --data-dir /var/lib/kaus
```

`--node-id` defaults to the hostname, which in a StatefulSet is the pod name,
so it differs between replicas and survives a restart. Create the index with
`PUT /v1/indices/posts` on any node and it is forwarded to every node the
placement names; the create fails if one of them cannot be reached, rather than
leaving half a cluster knowing about it.

### Replicas over a shared log

```bash
kausd --node-id a --kafka-brokers redpanda-0:9092,redpanda-1:9092
kausd --node-id b --kafka-brokers redpanda-0:9092,redpanda-1:9092 --follower
```

One topic per index, `{prefix}.{index}`, each with **exactly one partition** —
records in different partitions have no order relative to each other, and
replicas would diverge without reporting anything. The topics must exist.
`--write-streams` is not available in this mode: a replicated index has one log.

---

## Migrating from OpenSearch

The full guide, with the refusal-by-refusal mapping table, is
[docs/migration.md](docs/migration.md). The shape of it:

**What transfers unchanged.** Index lifecycle, `_bulk`, `_doc`, `_update/{id}`,
`_delete_by_query`, `_refresh`, `_search`, `_count`, `_search/scroll`, aliases,
`_cat`, `_cluster/health`, index templates and `_rollover`, all at the same
paths. Clients that identify a 7.x server and read `error.type` out of the
error envelope generally work — but **no third-party Elasticsearch client is
tested against Kaus in CI**, and none is claimed as supported. The differential
suite compares the two *engines* on 60 query shapes, writing each query twice,
once in each dialect; it does not exercise the translation layer.

The clients that *are* tested are the native ones in
[Kaus-search/kaus-clients](https://github.com/Kaus-search/kaus-clients) —
TypeScript, Python and Ruby — which speak `/v1` rather than the
Elasticsearch-compatible surface and run their suites against a live server.

**What has to change.** Queries Kaus refuses by name (`nested`, `knn`,
`more_like_this`, `span_*`, `geo_*`); aggregations outside the supported set;
field types that have no equivalent; absolute-score thresholds, because IDF is
global here; and `/_search` with no index.

**How the data moves.** There is no `_reindex` and no snapshot interchange —
OpenSearch snapshots hold Lucene codec files Tantivy cannot read. Reindexing
from OpenSearch into Kaus is the realistic path, and it is one script:

```bash
# 1. Translate the mapping. --strict fails unless it translates exactly.
curl -s localhost:9200/my-index/_mapping > mapping.json
kausctl migrate schema mapping.json --name my-index --out schema.json

# 2. Dry-run the copy: scroll out of OpenSearch, bulk into Kaus, verify counts.
./scripts/migrate-from-opensearch.py \
    --from http://localhost:9200/my-index \
    --to   http://localhost:8080/v1/indices/my-index \
    --schema schema.json --dry-run

# 3. Run it for real.
./scripts/migrate-from-opensearch.py \
    --from http://localhost:9200/my-index \
    --to   http://localhost:8080/v1/indices/my-index \
    --schema schema.json --batch 1000
```

The script is stdlib-only Python 3, writes nothing to the source, and makes
four conversions: it sends the source id as `"id"`, converts every date field
to epoch milliseconds, copies each text field into its `.keyword` twin, and
drops the fields the translator dropped.

**Running both side by side.** Dual-write from the application, keep reading
from OpenSearch, and compare. The cutover is safe when a sample of production
queries returns the same *set* of documents from both — not the same scores,
which it will not, and not the same order for anything score-thresholded until
you have re-tuned the threshold. [docs/migration.md](docs/migration.md) has the
checklist.

---

## Documentation

| | |
|---|---|
| [docs/design-decisions.md](docs/design-decisions.md) | Every algorithm, why it was chosen, and why each alternative was rejected |
| [docs/architecture.md](docs/architecture.md) | The read path and the write path |
| [docs/queries.md](docs/queries.md) | Every query shape, with its OpenSearch equivalent. Generated from the test suite |
| [FEATURES.md](FEATURES.md) | Complete feature inventory, every caveat attached |
| [docs/comparison.md](docs/comparison.md) | Kaus and OpenSearch, measured the same way, and a correction |
| [docs/benchmarks.md](docs/benchmarks.md) | How the hot paths were found, including the run that had to be thrown out |
| [docs/sharding.md](docs/sharding.md) | What sharding costs, what routing buys, and why they are not the same question |
| [docs/replication.md](docs/replication.md) | What a copy promises, and what it does not |
| [docs/deployment.md](docs/deployment.md) | Docker, Helm, the operator, replication, and all 42 flags |
| [docs/socket-protocol.md](docs/socket-protocol.md) | The optional socket transport: the frame format, and when it is worth a second port |
| [docs/migration.md](docs/migration.md) | Moving an index off OpenSearch |
| [docs/opensearch.md](docs/opensearch.md) | The compatibility layer, feature by feature |
| [docs/sizing.md](docs/sizing.md) | What it costs to run: memory, disk and CPU |
| [docs/throughput.md](docs/throughput.md) | Where the write ceiling is, and the five explanations that were wrong |
| [SECURITY.md](SECURITY.md) | The posture, stated plainly, and where to attack it |
| [docs/faq.md](docs/faq.md) | Short answers |
| [docs/adr/](docs/adr/) | Two decision records, both predating the sharding work |
| [examples/](examples/README.md) | Ten worked cases, each runnable, each checked by CI |
| [CHANGELOG.md](CHANGELOG.md) | What each version added, cost, and still does not do |
| [SPEC.md](SPEC.md) | The behavioural contract |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Build, test, verify, benchmark |

---

## Build

```bash
cargo build --release --bin kausd
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all
```

```bash
./scripts/verify.sh             # boots a server and checks every claim in this file
./scripts/run-examples.sh       # runs all ten examples and asserts what each is for
./scripts/parity/run.sh quick   # the differential suite against a real OpenSearch
```

The full parity run (`./scripts/parity/run.sh full`) needs Docker and about
seventeen minutes, and rewrites [docs/benchmarks.md](docs/benchmarks.md).
[CONTRIBUTING.md](CONTRIBUTING.md) has the rest.

## Related

[`Kaus-search/kaus`](https://github.com/Kaus-search/kaus) is the companion
project: a search engine built from first principles in Go, with a chapter and
a lab for each piece — inverted index, BM25, Levenshtein automata, FSTs, BKD
trees, segments. It is where these ideas are explained rather than optimised.

## Licence

Apache-2.0, the same licence as OpenSearch. See [LICENSE](LICENSE).
