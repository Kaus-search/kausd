# Changelog

Versions are about what the engine can be trusted to do, not how much was
written. Each entry says what changed, what it costs, and what is still not
there — the last of those being the part a version number alone never tells
you.

## Unreleased — across machines, and a door on the front

0.2 split an index into shards inside one process. This spreads those shards
over several machines, and then fits the engine with what a port reachable by
anybody else needs: credentials, permissions, TLS, and a ceiling on what one
request may cost. There are no numbers in this entry on purpose —
[docs/comparison.md](docs/comparison.md) is being measured again over the
cross-node path and with authentication on, and a figure from the old run would
not describe either.

### Added

- **`shard_nodes` in the schema, and forwarding between nodes.** An index says
  which node holds each shard; each node is started with `--node-id` and a
  `--peer id=url` for every other. A node opens the shards named for it and
  nothing else, so it never holds data another node owns. A request carrying a
  routing key can go to any node: one that routes elsewhere is sent on and the
  answer returned unchanged, so a client needs a routing key rather than the
  placement. One hop, never two — a forwarded request says who sent it, and a
  node that would forward it again fails saying the two are reading different
  placements. A bulk is sorted by node and each node's share sent once, in
  flight together.

  Placement lives in the schema rather than in each node's configuration
  because nodes configured separately can disagree about where a document
  belongs and there is no protocol here for noticing. The cost is that moving a
  shard is a schema change and nothing rebalances.

- **A search without a routing key now works across nodes.** It used to refuse.
  The node asked gathers from every node holding a shard and merges, and by
  default it pays two round trips rather than one: the first sums the document
  frequencies of the query's terms across the cluster, the second hands every
  node the same totals to score against. Without that each node scores against
  the fraction of the corpus it holds, and merging those scores orders the
  results wrongly — a term that is common overall but rare on one node drags
  that node's documents to the top of every page.

  `search_type=query_then_fetch` declines the first round trip and takes
  Elasticsearch's answer instead. `allow_partial_search_results` decides what
  happens when a node does not reply, and **defaults to false**, which is the
  opposite of Elasticsearch: a search quietly missing a node's documents is a
  200 carrying a plausible wrong answer that the caller cannot tell from a
  right one. Set it and an incomplete answer comes back marked `timed_out`.

  Unchanged: aggregations, collapse, an explicit sort and cursors still need a
  routing key, for the reasons below. `_count`, index statistics and a get by
  id under a routing field still need every shard on the node asked.
  (The last sentence of this entry said the Elasticsearch-compatible
  `/{index}/_search` does not scatter. It did not when this was written; it
  does now, through the same code as the native route.)

- **A second copy of every shard, and reads that fail over to it.**
  `shard_nodes` can list several nodes per shard: the first leads it, the rest
  follow. The leader ships a write to every copy before answering the client,
  so a write that has been acknowledged survives losing the leader immediately
  afterwards. Reads go to the leader while it answers and to a copy when it
  does not. The protocol is not "here is the write" but "here is the log from
  where you are", and the copy answers with the offset it wants next, which
  covers the steady state, a copy that missed a push, and a copy that has just
  restarted with one shape and nothing persisted about any peer.

  What it costs: every copy multiplies the write work and the disk, and a write
  waits for the slowest reachable copy. What it does not do is promote. A copy
  that started taking writes because it could not reach the leader would be a
  second leader, and two leaders diverge; choosing between them safely needs
  agreement among a majority, and Kaus has no component that provides one. So
  writes to a lost leader's shards are refused until an operator moves the
  placement. Refusing a write is recoverable; splitting an index is not.

- **Authentication and authorization.** One JSON credentials file named by
  `--auth-file` holds users, API keys and roles. A password is argon2id,
  because a person chose it and the cost per guess is the defence; an API key
  is SHA-256 of 256 bits from the operating system, because there is no
  guessing attack to slow down and argon2 there would put a ceiling of a few
  hundred requests a second on the whole server. Roles take Elasticsearch's
  shape — cluster privileges, index privileges over name patterns — because
  people arrive already knowing it. The default does not: nothing is permitted
  unless some role permits it, and a request whose required privilege cannot be
  worked out is refused rather than waved through.

  The check is one middleware in front of every route, not a line in each
  handler, because a handler that forgets to check is a hole. A test reads the
  router's source and asserts every registered path reaches an arm in the
  method-and-path table, so adding a route and forgetting the permissions fails
  the build rather than the audit.

  With no credentials file Kaus still authenticates nobody and permits
  everything, which is what a laptop wants — and it now says so loudly at
  startup, because the failure that invites is otherwise silent. `/healthz`
  and `/readyz` answer either way: Kubernetes cannot present credentials and a
  probe that 401s takes the pod down.

- **TLS, served directly.** `--tls-cert` and `--tls-key`. Plain HTTP stays the
  default, because a laptop wants it and because in a service mesh the sidecar
  already does this job. Both files are read and checked at startup, so a wrong
  path or a key that does not match the certificate stops the server rather
  than failing every connection later. The crypto provider is chosen explicitly
  — `aws-lc-rs`, for the X25519MLKEM768 hybrid key exchange — because two are
  in the dependency tree and rustls otherwise panics on the first HTTPS
  connection, long after the deployment looked successful.

- **A ceiling on what one request may cost.** `size`, `from`, clause count,
  nesting depth, `terms` values, aggregation buckets, inner hits, pattern
  length and sort keys are all checked before any of the request runs. A
  deadline was never enough for this: it ends the request after the memory has
  already been taken. The numbers are Lucene's and Elasticsearch's where they
  have one — 1,024 clauses, 65,536 buckets — so that a working query does not
  find a lower ceiling here. `--max-search-size`, `--max-clauses` and
  `--max-agg-buckets` move them; `--no-cost-limits` removes them all.

- **A rate limit per caller.** A token bucket, off unless `--rate-limit-rps` is
  set, with `--rate-limit-burst` for what accumulates while a caller is quiet.
  The caller is the authenticated user or API key rather than the address,
  because behind a load balancer every request arrives from one address and a
  per-address bucket would be one bucket for everybody. There is no default:
  the right number depends entirely on the deployment, and one that guessed
  wrong would turn working clusters into ones returning 429 after an upgrade.

- **Backup and restore, in one call, across the cluster.** Repositories already
  took OpenSearch's shape; now a backup and a restore each span every node from
  the one call. A node can only back up the shards it holds, so the node asked
  passes the request on and a node asked by a peer handles its own and stops.
  A backup that could not reach a node fails the whole call, because a backup
  quietly missing a shard is discovered when it is restored.

  `POST /v1/_snapshot/{repo}/{name}/_restore` works against a running node, and
  refuses to restore over an index that already exists. Swapping the files an
  index is serving from means quiescing it, swapping them and reopening it, and
  getting that wrong costs data rather than uptime; creating an index is a
  problem every boot has already solved. Replacing one is therefore two steps —
  restore under another name and move the alias, or delete and restore — and an
  operator can see the state at each point.

### Also

- The documentation said `kausctl restore` existed. It never has: there is no
  such subcommand, and restoring is the HTTP call above. The feature list also
  called `crates/kaus-parity` a stub, and said there were no aliases, no way to
  add a field to an existing index, no object-storage backend and no restore
  API — all four wrong, two of them for a while.

### Still not there

Promotion when a leader is lost, rebalancing a shard onto another node, schema
propagation of any kind (an index must be created on every node), aggregations
and sorting across nodes, and document- or field-level security.

## 0.2.0 — local sharding, routed

An index can be split into several Tantivy indices under one name, with a
document placed by hashing its routing key. One machine, one process: this
buys write and query throughput, not capacity. Sharding across machines is
[1.0](#planned).

### Added

- **`shards` and `routing_field` in the index schema.** `shards: 1`, the
  default, is the unsharded engine byte for byte — same directory, same name,
  nothing routes or merges. Both are part of the on-disk layout rather than
  tuning: changing either means reindexing, because they decide where every
  document lives.
- **`?routing=` on search**, as in Elasticsearch, sending a query to the one
  shard that can hold its answers. A routed search is a single-index search:
  it costs what the unsharded engine costs and does everything the unsharded
  engine does.
- **Global IDF across shards.** A fanned-out search gives every shard the
  summed collection statistics of all of them, so a term is weighed against
  the whole corpus. Without it, scores from different shards are computed on
  different scales and merging them orders the results wrongly.
- **`number_of_shards` honoured** when translating an OpenSearch create-index
  body, in both the flat and nested spellings, as a string or a number.

### Measured

Two measurements, and they say different things because they ask different
questions.

**In process**, against 200,000 documents with every core busy
(`crates/kaus-index/tests/routing_vs_filter.rs`):

| | queries/s | |
|---|---:|---:|
| one index, narrowed by a tenant filter | 5,777 | — |
| 16 shards, routed | 125,917 | **21.8x** |

Both return an identical set of documents, which the test asserts before it
reports a timing. The difference is mechanism: a filtered query walks the text
query's postings across the whole corpus and discards fifteen sixteenths of
what it finds; a routed query never has those documents to discard.

**Over HTTP**, the same corpus through the server
([docs/comparison.md](docs/comparison.md)):

| | index/s | query/s | p95 ms | memory MB |
|---|---:|---:|---:|---:|
| Kaus 0.1 | 62,286 | 3,887 | 22.1 | 335 |
| Kaus 0.2, unsharded | 62,409 | 3,807 | 23.6 | 381 |
| Kaus 0.2, 16 shards routed | 42,419 | 11,209 | 5.9 | 477 |
| OpenSearch 2.17.1 | 45,058 | 4,421 | 17.5 | 2,559 |

Twenty-two times in process becomes **2.9x** through the server, because a
request carries HTTP and JSON that routing does not make cheaper. The
in-process figure is the search getting faster; the HTTP figure is what a
caller sees, and it is the one to plan with.

Three things to take from the second table. 0.2 did not cost 0.1 anything:
unsharded, the two are the same engine. Routed sharding is worth **2.5x
OpenSearch's query throughput at a fifth of the memory**, and its p95 is
better by more than its average is.

> **Superseded.** The OpenSearch row above was measured with **one shard and
> no routing** while the Kaus row had sixteen shards and a routing key, so
> each Kaus query searched a sixteenth of the corpus and each OpenSearch
> query searched all of it. The ratios in this section therefore measure the
> configuration as much as the engine. Measured with the same shard count on
> both sides, the figure is 1.7x, not 2.5x. See
> [docs/comparison.md](docs/comparison.md). Left in place because it was
> published, and deleting it would hide that.

And it indexes **within 6% of OpenSearch** -- 42,419 documents a second
against 45,058 -- while still giving up 32% against unsharded Kaus. That
last figure was 11,774 when sharding first landed, a fifth of unsharded, and
getting it here took two fixes: dividing the `--writer-threads` budget
between the shards instead of giving each the whole of it, and giving an
index one write log for all its shards instead of one each. What remains is
sixteen index commits a second against one; with commits out of the way
sixteen shards match one. So sharding is now a question of whether routing
suits the workload, rather than a write-throughput cliff to think twice
about.

### Not supported on a scattered search

Aggregations, collapse, an explicit sort and cursors refuse with an error that
says to pass `routing`. None can be merged correctly from each shard's
finished results — an average has lost its count, terms buckets have lost the
tail each shard trimmed, a collapse can return one group twice, a cursor
describes a position in one reader. Each could be made to return a plausible
number instead, and a plausible wrong number is the worst outcome available
here, because nothing downstream can tell it is wrong. All of them work on a
routed search.

### Also

- The feature inventory no longer claims Kaus has no replication and no
  backup. Both ship, both have CI jobs against a real Redpanda and a real S3
  server; two empty placeholder modules left beside the real ones had made the
  stale text look true.

## 0.1.0

The single-machine engine: one index, one copy, one binary. Write streams,
scroll, counters that re-rank without a reindex, exact aggregations,
replication over a shared log, snapshots to object storage, and an
Elasticsearch-compatible API. Measured against OpenSearch throughout — see
[docs/benchmarks.md](docs/benchmarks.md) and [docs/sizing.md](docs/sizing.md).

## Planned

**1.0 — a cluster that does not need an operator to survive a node.** Most of
what this said — placement across machines, a query path that answers when a
copy is unreachable, a second copy of every shard — has landed since and is in
[Unreleased](#unreleased--across-machines-and-a-door-on-the-front). What is
left is the part that needs agreement among a majority of nodes, and the parts
built on it: automatic promotion when a leader goes, rebalancing a shard onto
another node, and propagating a schema so an index does not have to be created
on every node by hand. Aggregations and sorting across nodes are the remaining
query-path gap.

The measurements in [docs/sharding.md](docs/sharding.md) are still the reason
this is a version rather than a flag — distribution costs what it costs, and
the honest claim for it is capacity, not speed.
