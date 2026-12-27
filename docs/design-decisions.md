# Design decisions

Every significant algorithm in Wagon, why it was chosen, what the alternatives
were, and why each of those was rejected.

Most of this is collected from the source, where the reasoning was written down
at the time: `crates/wagon-api/src/replicate.rs`,
`crates/wagon-ingest/src/wal.rs`, `crates/wagon-ingest/src/writer.rs`,
`crates/wagon-auth/src/secret.rs`, `crates/wagon-core/src/limits.rs`,
`crates/wagon-snapshot/src/lib.rs`, `operator/src/failover.rs`. Where the code
records no reason, this page says **rationale not recorded** and describes what
the thing does instead of inventing a motive. That marker appears eight times
below. It is not an oversight in this document; it is the state of the
repository.

Measurements quoted here come from [sharding.md](sharding.md),
[throughput.md](throughput.md) and [comparison.md](comparison.md), each of
which says how it was measured.

---

## Storage and the segment format

**Chosen: Tantivy 0.26, one `tantivy::Index` per shard.**

`crates/wagon-index` wraps it. A document write is `delete_term(id)` +
`add_document`, so every index operation is an upsert. Nothing is visible to
readers until a commit; a background thread commits every
`commit_interval_ms` (1000 ms by default) when there is anything pending, and
the new reader is published with `arc_swap`, so a reader is an `Arc` bump and
a request sees one commit for its whole life whatever the writer does
meanwhile. The directory is `MmapDirectory`.

**Rationale not recorded.** No ADR and no module comment says why Tantivy
rather than something else. What the code does show is which of Tantivy's
capabilities Wagon is built on top of, and therefore what any replacement would
have had to provide:

| Used | Where | What depends on it |
|---|---|---|
| `Searcher::search_with_statistics_provider` / `Bm25StatisticsProvider` | `wagon-index`, `wagon-collect` | Global IDF across shards, which is what keeps sharded scores identical to unsharded ones to 1e-4 (`crates/wagon-index/tests/global_idf.rs`) |
| `DistributedAggregationCollector`, `IntermediateAggregationResults::merge_fruits` | aggregation merging | Aggregations over a sharded index |
| Columnar fast fields | `wagon-index/src/fastfields.rs` | Expression scoring, sort keys, aggregations |
| Term ordinals | `wagon-collect` | Sorting and tie-breaking on integers rather than text; see [architecture.md](architecture.md#the-read-path) |

### Alternatives

**Writing an index format.** Rejected, rationale not recorded. The observable
argument is that nothing Wagon is distinctive for lives in the postings: the
counter store, the document store and the expression language are all
*beside* the Tantivy index, not inside it, and the three-store split in
[architecture.md](architecture.md) is the design. The companion project
[`wagonse/search-engines-book`](https://github.com/wagonse/search-engines-book) is where inverted
indexes, BM25, Levenshtein automata, FSTs and BKD trees are built from first
principles; this repository is not that project.

**Lucene through JNI.** Rejected, rationale not recorded. What can be said is
what it would have cost, because two of the measured results in
[comparison.md](comparison.md) depend on there being no JVM in the process:
472 MB of resident memory against OpenSearch's 2,672 MB, and a p95 of 7.2 ms
against 16.3 ms, of which that page attributes most to garbage collection —
"Wagon has no collector to pause it, which shows up in the tail long before it
shows up in the mean." A JNI binding would have kept the index format and
given both of those back.

**`tantivy-py`.** Not a real alternative: it is a Python binding to the same
library, and Wagon is a Rust process. Listed only because it comes up.

### What this costs

Tantivy's feature set bounds the engine's, and where it provides a piece the
cost of using it is wiring rather than invention: highlighting is Tantivy's
offsets, and the eighteen language analyzers are its Snowball binding. What it
does not provide, Wagon does not have in the index: the shipped
analysers remove no stop words and add no synonyms, and an index that wants
either says so. Vector search is the one place Wagon went
past it -- Tantivy has no kNN, so `knn` reads a fast-field column itself,
either scanning it exactly or walking an HNSW graph written here and kept
beside the segment. Where Wagon goes beyond
Tantivy it does so by putting another store next to the index, which is
exactly what the counter store is, and why a like does not reindex a
document.

---

## Durability: the write-ahead log

**Chosen: a local append-only segmented log with a CRC per record, and a
single-writer fence on the offset.**

Every mutation — a document, a counter bump, a delete — becomes a
`WriteEvent` with a monotonically increasing offset, is made durable in the
log, and is then applied by exactly one writer. That is non-negotiable 4 in
[SPEC.md](../SPEC.md), and it is why no path in the engine needs
retry-on-conflict: nothing else writes.

### The format

A directory of segment files, each named for the first offset it holds:

```text
segment header: "KAUSWAL\x01"  (8 bytes)  base_offset: u64 LE  (8 bytes)
record:         offset: u64 LE   len: u32 LE   crc: u32 LE   payload: len bytes
```

The payload is the JSON encoding of the event. `wal.rs` gives three reasons for
JSON rather than a compact binary codec: `WriteOp` is an internally-tagged enum
and `DocPut` carries an arbitrary `serde_json::Value`, neither of which a
non-self-describing codec such as bincode can round-trip; the log is the write
protocol, and being able to `tail` and `grep` it during an incident is worth
real money; and the cost is paid once per write, not once per query.

A record larger than 64 MiB is treated as a torn length prefix rather than an
allocation request.

### Torn tails

`Wal::open` scans forward from the start of each segment and stops at the first
record with a short header, a length running past end-of-file, or bytes that do
not match their checksum. It truncates the file to the end of the last good
record and deletes later segments. A partial write is therefore discarded
rather than handed to the writer as a corrupt event, which is the whole point
of checksumming each record.

### The fence, and the offset model

`ApplyGate` holds the authoritative `next_offset` for a stream. `Writer::apply`
takes the gate and then:

- an event **below** the fence is dropped as already applied — this is what
  makes replay idempotent, so a crash cannot double-count an `Incr`;
- an event **above** the fence is an error, not a skip: `"gap in the write log:
  expected offset N, got M. Events are missing; refusing to apply out of
  order"`;
- an event **at** the fence is applied, and the fence advances *whatever the
  outcome* — including when the event fails or is fenced by epoch. Advancing
  only on success would turn a bad event into a permanent gap, and the next
  good event would then be refused as one.

The same gate is what a snapshot takes, which is how a snapshot's recorded
offset is provably the one matching the files it just wrote.

### `--wal-sync`

| Policy | fsync | A process crash | A power cut |
|---|---|---|---|
| `always` | before `append` returns | loses nothing | loses nothing, if the drive does not lie about its write cache |
| `interval` (default) | at most once per interval, from a background thread and from `append` when the interval has elapsed | loses nothing | loses up to one interval |
| `never` | never | loses nothing | loses whatever the kernel has not written back — on Linux up to `dirty_expire_centisecs`, typically 30 s |

In every policy the record is written through to the OS before `append`
returns, so the policies differ only in what survives the machine losing power,
never in what survives the process dying. `never` is described in the source as
appropriate only when the log is a replica of a durable upstream, never for a
standalone deployment of record.

The default is `interval`, and the honest description of it is in the source:
"a bounded window of data loss in exchange for not paying a device flush per
write". OpenSearch's default is the other way round — it fsyncs its translog
per bulk request — which is why matched-durability comparisons in
[comparison.md](comparison.md) run Wagon with `--wal-sync always`.

### Group commit

`Wal::append_batch` appends a whole slice under one lock and applies the sync
policy once at the end: with `always`, a batch of 500 events costs one device
flush, not 500.

The bulk path cannot hand over the whole slice, because a later operation in a
request may depend on an earlier one having been applied, so it uses
`Wal::batch` instead — a run that holds the lock while the caller appends and
applies one event at a time, and flushes once on `finish` (or on drop, if the
run was abandoned part way). Either way no other writer interleaves.

This mattered: before a request stopped flushing the log once per *document*,
matching OpenSearch's durability was not affordable at all.

### Alternatives

**An LSM tree underneath.** Rejected, rationale not recorded. What the layout
shows is that an LSM would be a replacement for the *stores*, not for the log.
Tantivy's segment set is already immutable-and-merged; the counter store and
document store are in memory and persisted by snapshot. The log is not the
store and never has been — it is the ordering mechanism that makes one writer
per index possible.

**A second journal, per store.** Rejected, and here the reasoning is recorded,
in `wagon-snapshot`'s module docs, in the inverse: the three stores must be
frozen *together*, because if the counters were persisted a few milliseconds
after the index, events applied in that window would be in the counter files
and absent from the index files, and replay would apply them to the counters a
second time while the index saw them for the first. Per-store journals would
reintroduce exactly that skew, with per-store offsets that nothing reconciles.
One log and one fence per stream is what makes the three stores have one
answer to "where did you get to".

### What this costs

A document is written twice: once as JSON into the log, once into Tantivy. The
log's JSON encoding is larger and slower to parse than a binary one would be.
And `--wal-sync interval`, the default, is a data-loss window that an operator
has to decide is acceptable.

---

## Sharding and routing

**Chosen: hash partitioning on a declared routing key, FNV-1a 64-bit, modulo
the shard count.**

```rust
// crates/wagon-core/src/schema.rs
pub fn shard_of(&self, routing_key: &str) -> usize {
    if self.shards <= 1 { return 0; }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in routing_key.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    (hash % self.shards as u64) as usize
}
```

The routing key is the value of the schema's `routing_field`, or the document's
id where no `routing_field` is declared. `shards: 1`, the default, is the
unsharded engine byte for byte: same directory, same name, nothing routes and
nothing merges.

### Why FNV-1a rather than `DefaultHasher`

Recorded, in the comment above the function: the hash decides where a document
lives on disk, so it has to give the same answer in every process and every
release. Rust's `DefaultHasher` output is explicitly not guaranteed across
versions, and a change to it would silently send a document's updates to a
different shard from the one holding it. FNV-1a is small, stable, and specified
by something other than the standard library's discretion.

This is a correctness constraint, not a performance one. Any stable hash would
do; an unstable one would strand data.

### Why hash partitioning rather than range or round-robin

**Rationale not recorded** as a comparison. The arguments below follow from
properties the code does document.

**Range partitioning** — shard by key interval rather than by hash — buys two
things Wagon does not currently have a use for and costs one it depends on. It
buys range-scoped queries (a search over a key interval touches only the shards
covering it) and cheap rebalancing (split a hot range, move half). It costs a
*maintained range map*: a mutable mapping from interval to shard that every
node must agree on. Wagon has nowhere to put one. Placement lives in the index's
schema, written by hand, precisely so that "one copy of the placement, read by
all of them, cannot disagree with itself" ([sharding.md](sharding.md)); a range
map that changes as data moves is the opposite of that, and the thing that
would keep it consistent is the consensus component Wagon does not have (see
[Consensus](#consensus-and-why-wagon-does-not-implement-one)). Hash
partitioning needs no map at all: the placement is a pure function of the key
and the shard count.

**Round-robin** — place each document on the next shard — spreads documents
perfectly evenly and destroys routing entirely. Under it, a key says nothing
about where its documents are, so every get, every update and every query
becomes a scatter. The code already shows what that costs, because it is what
happens today in the one case where the id is not the routing key: a get by id
on an index with a `routing_field` asks every shard, and on an index spread
across machines it is refused outright, because "not found" and "not here" are
different answers. Round-robin would make that the behaviour for everything.

Hash partitioning is the compromise: even *key* distribution with no map to
maintain, at the price of uneven *document* distribution when keys are skewed.

### What the routing key buys

Measured in `crates/wagon-index/tests/shard_fanout_cost.rs` and
`routing_vs_filter.rs`, 200,000 documents, every core busy:

| | queries/s | against one index |
|---|---:|---:|
| one index | 10,507 | — |
| 16 shards, scattered, global IDF | 5,462 | 0.52x |
| 16 shards, routed | 119,169 | 11.34x |

A factor of twenty-two separates the two ways of sharding the same data. The
honest comparison is the second test, which pits a routed query against the
tenant filter an application would otherwise write, and asserts both sides
return an identical set of documents before reporting any timing:

| 200,000 documents, 16 tenants | queries/s | |
|---|---:|---:|
| one index, tenant filter | 5,777 | — |
| 16 shards, routed | 125,917 | 21.8x |

The difference is all mechanism. A filtered query walks the text query's
postings across the whole corpus and discards fifteen sixteenths of what it
finds; a routed query never has those documents to discard.

### What the routing key costs

Three things, all in [sharding.md](sharding.md):

- **Keyless queries still scatter.** A search across every tenant pays the
  scatter-gather cost, and so does any aggregation over the whole corpus.
- **Skew is not balanced away.** Hashing spreads keys evenly, not documents.
  One tenant with a tenth of the corpus puts a tenth of the corpus on one shard
  and sends all of its traffic there.
- **The key is part of the data model, not configuration.** It decides where
  every document lives, so choosing it wrongly is corrected by reindexing.
  `shards` and `routing_field` are part of the on-disk layout and cannot be
  changed on an index that has data.

And sharding costs writes. A sharded index pays commit amplification: sixteen
independent Tantivy indices each fresh within a second is sixteen commits a
second against one, and the fixed cost of a commit does not shrink because the
shard holds a sixteenth of the documents. It is about 32%, it is paid in disk
rather than CPU, and [sharding.md](sharding.md) records the two things that
used to cost far more than that — each shard taking the whole
`--writer-threads` budget, and each shard having its own write-ahead log —
along with the microbenchmark that measured fsyncs APFS was serving from cache
and drew the wrong conclusion from them.

---

## Scatter-gather and scoring

**Chosen: `dfs_query_then_fetch` by default — collect the cluster's term
statistics first, then score every node against the same totals.**

A search with no routing key makes the node it reached the coordinator. By
default it makes two round trips:

1. `POST /_internal/{index}/_term_stats` to every node holding a shard. Each
   reports the document frequencies of the query's terms. The coordinator sums
   them.
2. `POST /_internal/{index}/_shard_search` to every node, handing each the same
   totals to score against, via Tantivy's `Bm25StatisticsProvider`.

The hits are then merged by score, ties broken on id, and paging applied once
over the merged list rather than once per node.

### Why, and what per-shard statistics would do

Recorded in `read.rs` and [sharding.md](sharding.md). BM25 weights a term by
its rarity in a collection. A node holding a sixteenth of the corpus computes
`idf` from a sixteenth of the occurrences, so its scores are on a different
scale from another node's. Merge them and a term that is common overall but
rare on one node drags that node's documents to the top of every page.

The error is not bounded and not visible. Its shape depends on how documents
happened to land, which is why the same query over the same data can come back
in a different order after a reindex. Elasticsearch accepts this by default and
describes the result as usually close enough, which it usually is and sometimes
is not.

Keeping global IDF also means sharding Wagon does not change its scores:
sharded scores match unsharded ones to 1e-4, asserted by
`crates/wagon-index/tests/global_idf.rs`, which also asserts that shards scoring
alone do *not* match — with the provider removed, the top hit scores 6.97
against 7.70, about 9.5% out — so the test cannot pass by accident.

### What the extra round trip costs

Two costs, both measured or stated:

- **Throughput.** At 16 shards in one process, scattering with local statistics
  gives 7,630 queries/s and scattering with global statistics gives 5,462.
  Keeping global IDF roughly doubles the scatter penalty.
- **Latency.** A local query takes between 0.25 and 0.9 ms. An intra-zone round
  trip is roughly 0.2 to 0.5 ms. [sharding.md](sharding.md) states this
  plainly: the network is the same size as the entire query, so a distributed
  query is roughly double the local one before the coordinator has merged
  anything — and the statistics trip makes that two round trips, not one.

### How the choice is offered

| Query parameter | Default | Meaning |
|---|---|---|
| `search_type` | `dfs_query_then_fetch` | Statistics trip first. `query_then_fetch` skips it and lets each node score against what it holds. Any other value is a 400 that explains both. |
| `allow_partial_search_results` | `false` | Whether to answer at all when a node does not reply and no other copy of its shards answers either. |

It was settled by making it the caller's choice with the safe one as the
default. Both parameters are read by one function, `read::scatter_from`, shared
between `/v1/indices/{index}/_search` and the Elasticsearch-compatible
`/{index}/_search`, so the two surfaces cannot drift into disagreeing about
what the default is — "the kind of difference nobody finds until the scores do
not match".

### Where global statistics are not available

Not every term can be collected in the first trip. A `fuzzy`, `regexp`,
`prefix` or `wildcard` query does not know its terms until it walks each
segment's dictionary, so there is nothing to ask for, and those terms fall back
to each node's own statistics — which is what Elasticsearch does for every
term.

### `allow_partial_search_results`, and the one deliberate departure

Elasticsearch defaults this to true: a search that lost a shard returns 200,
the reachable shards' hits, and a count of failed shards somewhere in the body,
which almost nothing reads. Wagon defaults it to false. A search missing a
shard's documents is not a slower search, it is a different answer, and the
caller cannot tell. The error names the shards that could not be read and says
how to ask for the incomplete answer instead; ask for it and the response comes
back marked `timed_out: true`, because the one thing worse than a partial
answer is a partial answer that looks complete.

### What refuses on a scattered search

Collapse and cursors need a routing key. A collapse can return one group twice,
and a cursor describes a position in one reader; either could be made to return
something plausible, which is the worst outcome available, because nothing
downstream can tell it is wrong.

### What an aggregation sends between nodes

Aggregations refused as well, until they stopped being merged from finished
results. A node sends its *fruits*: every `terms` bucket before the cut to
`size`, a sum and a count rather than an average, the distinct values of a
`cardinality` rather than how many there were. Merging those is exact.

[ADR 0002](adr/0002-sharding-feasibility.md) names the choice this makes for
`cardinality`: ship the distinct values, at a cost proportional to how many
there are, or switch to the approximate sketch a distributed engine normally
uses. **Rejected: the sketch**, because it gives up the guarantee the README
sells for a cost only a very high-cardinality field pays. Percentiles are a
sketch already, on one shard as on many, and sketches merge without loss.

A node running a version that sends no fruits makes the search fail rather than
answer without its documents. During a rolling upgrade of an index spread
across nodes, aggregations refuse until every node has the new version.
---

## Replication

Wagon has two replication mechanisms. They are independent, they solve different
problems, and the documentation has historically conflated them.

| | Shared-log replication | Shard-copy replication |
|---|---|---|
| Configured by | `--kafka-brokers`, `--follower` | `shard_nodes` with several nodes per shard |
| Unit | a whole index | one shard |
| Transport | a Kafka/Redpanda partition, one per index | HTTP `POST /_internal/{index}/_replicate` |
| Who writes | one leader per index, elected by nobody | the first node named for each shard |
| Role change | `PUT /v1/_cluster/role`, `POST /v1/_cluster/promote` | `POST /v1/_cluster/promote` |
| Fencing | epoch stamped into the log | none — epochs are unclaimed (see below) |
| Code | `wagon-ingest/src/{source,kafka,write_log}.rs` | `wagon-api/src/replicate.rs` |

### Shard-copy replication: synchronous push before the client is answered

**Chosen: the leader ships a write to every copy before answering the client.**

A write that has been acknowledged is on every copy that was reachable, so
losing the leader immediately afterwards does not lose the write. Elasticsearch
makes the same promise and pays the same round trip; what it does differently
is read from replicas by preference, which is why a read there can precede a
write it followed.

The protocol is deliberately not "send the write". It is "send the log from
where you are", and the copy answers with where it is now:

1. The leader sends an empty push, which asks the copy for its offset.
2. It reads its own log from there and sends up to 512 events.
3. The copy applies them and answers with the offset it wants next.
4. Repeat until the copy asks for an offset the leader has nothing past.

One shape covers three cases that would otherwise be three mechanisms: the
steady state, a copy that missed a push while unreachable, and a copy that has
just restarted from its checkpoint. The sender never has to be right about
where a copy is — it guesses, the copy corrects it, and the correction is the
acknowledgement. Nothing is persisted about a peer, so nothing about a peer can
go stale.

A copy more than 4,096 events behind (512 × 8 chunks) is not caught up by a
single write: that would make an unrelated client wait for the backlog. It
stays behind, reads keep going to the leader, and the next writes move it
along. A copy that cannot be reached at all is logged and skipped — the write
is already durable on the leader, and failing it would throw away work the
client has been told nothing about.

Shipping happens in a middleware (`replicate::layer`), not in each write
handler, "because there are a dozen write handlers across two API surfaces and
the one that got missed would be the one that lost data". The layer reads which
requests write from the same route table `wagon-auth` uses for permissions,
rather than keeping a second list that could disagree with it.

#### Alternatives

**Asynchronous replication.** Rejected: it breaks the one promise the feature
exists to make. Acknowledging before the copies have the write means a leader
lost immediately afterwards loses an acknowledged write, which is the failure
replication was added to prevent.

**Quorum (ack when a majority have it).** Rejected, and the reason is recorded
in the inverse: quorum writes are only useful alongside quorum *reads* and an
election, and the election is the part Wagon has no component for. Without one,
a quorum ack buys a slightly better tail latency and nothing else, while making
"which copy has the write" a question with more than two answers.

**Chain replication.** **Rationale not recorded** — the repo does not consider
it. It would give the same durability with the leader sending one message
instead of N, at the price of a longer critical path and a dependency on a
reliable configuration manager to repair the chain when a link dies. That
manager is the same missing component as above, so chain replication does not
avoid the problem; it relocates it.

**A Raft group per shard.** See [Consensus](#consensus-and-why-wagon-does-not-implement-one).

#### Why writes go only to the leader

Recorded in [replication.md](replication.md). A node holding only a copy of a
shard forwards writes for it rather than applying them. Two nodes applying
their own writes to the same shard would give the two copies different
histories, and the next thing the leader replicated would overwrite one of them
— a write acknowledged and then lost.

#### Why reads go to the leader too

Wagon does not spread reads over copies. A replica is a moment behind, and
reading from one would let a search miss a write that had already been
acknowledged. A copy is used only when the leader does not answer, and then the
search says so if anything was missing. This is the opposite of Elasticsearch's
default and it is a deliberate trade: no read scaling from copies, in exchange
for reads that cannot go backwards.

`refresh=true` is carried through the push, so it means visible on *every*
copy. A copy that had the document but had not committed it would answer a
failover search exactly as though the write had never arrived. The cost is a
commit per refreshed write on every copy, which is what the caller asked for.

#### What a copy costs

Each copy multiplies the write work and the disk. A write is acknowledged only
once the copies have it, so write latency includes the slowest reachable copy.
Searches do not get faster with more copies. And a copy applies each document
by deleting its id first, where a leader does not: it has no log of its own to
tell it which documents its index already holds, so it must assume it may be
sent an event twice — which it will be, after a restart, until a snapshot gives
it a checkpoint.

### Shared-log replication: one partition, many readers

**Chosen: every replica consumes the same Kafka/Redpanda partition
independently.**

One topic per index, `{prefix}.{index}`, each with exactly one partition —
records in different partitions have no order relative to each other, and
replicas would diverge without reporting anything. A leader appends and applies
in one critical section and does not consume its own writes back. A replica
never appends; it consumes from its own position and applies what it finds.
"Two nodes, one log, no conversation between them."

The `EventSource` contract is explicitly **at least once**: a source may hand
back an event the writer has already seen, after a reconnect, a rebalance, or a
restart from a committed offset that lagged the applied one. The writer
deduplicates on offset, so no source implementation is required to be
exactly-once, and the contract says none should pretend to be.

Roles change without a restart through `PUT /v1/_cluster/role`. Both promotion
and demotion are refused on a node with no shared log, and the refusal messages
say why: a demoted standalone node "would refuse every write and never receive
another — a silent outage dressed as a successful API call".

### Epoch fencing: what it actually prevents

An epoch is `(log end offset at promotion, node id)`. A promoted node claims a
fresh one; every event it writes carries it; and every writer, on every node,
drops an event whose epoch is older than the newest it has seen.

```rust
// crates/wagon-ingest/src/writer.rs
if event.epoch < *seen {
    // ... fence advances, event is never applied
    return Ok(ApplyOutcome::Fenced(event.offset));
}
```

**What it prevents:** a deposed leader's writes being applied anywhere. The
broker offers no fencing of its own, so a leader that has been replaced can
still append to the partition — nothing can stop that. The events are stopped
on the way *in*, by every node that reads them, and they all read the same
order and reach the same conclusion. No node has to reach the old leader, and
nobody has to shoot it in the head.

Three details that matter:

- **The fence advances on a fenced event.** Skipping it would turn a stale
  write into a gap, and the next good event would be refused as one.
- **Promotion does not wait for the new leader to be caught up**, deliberately:
  a node that cannot reach the end of the log is exactly the node you are
  promoting away from. What makes it safe is not that the new leader is ahead,
  but that the old one's writes stop counting the moment the new epoch appears
  in the log.
- **A leader re-claims an epoch at boot.** The epoch is not persisted but the
  events stamped with it are, so a leader that restarted without re-claiming
  would come back unclaimed, replay its own higher-epoch events, and then fence
  every write it made afterwards — accepting them, answering 201, and
  discarding them. There is a test for exactly that. Restarting the leader is
  the last step of every rolling update, so this is the rollout path, not an
  edge case.

**What it does not prevent, and this is the sharp edge:** the event still
reaches the log. Nothing can withdraw it, so it is dropped by every applier
including eventually the node that wrote it. What *has* changed is that the
client is no longer told otherwise: the acknowledging path turns a fenced
outcome into `409 not_leader`, naming both epochs and the offset and saying
to retry against the current leader, and the loss is logged at `warn` and
counted in `wagon_fenced_writes_total`. The fence protects the index's
consistency; the refusal is what protects the client.

Note the asymmetry that makes this work: a fenced outcome is an ordinary
`Ok` everywhere else. Startup replay, the follower loop and push replication
all run over logs that may contain a superseded leader's records, and for
them dropping one is the correct, expected thing — a node that errored on it
could never start again. Only `stamp_and_apply`, the single path that answers
a client, treats it as a failure.

Still missing: there is no divergence log. The fenced record stays in the
shared log and Wagon will not replay it against the new leader for you.

**Epoch fencing does not apply to shard-copy replication.** `promote()` refuses
on a node with no `--kafka-brokers`, so without a shared log no epoch is ever
claimed, every event carries `Epoch::none()`, and the comparison above never
fires. In that mode the protection against two leaders is procedural, not
mechanical: the promote route probes the current leader and refuses while it
answers.

### Promotion today

The engine still will not promote *on its own*: a node that cannot reach
another knows only that it cannot reach it, and two nodes that both decide they
lead will both accept writes and diverge. But promotion is no longer only "an
operator edits a schema by hand":

- `POST /v1/_cluster/promote` takes over the shards of an index whose leader is
  gone. It probes the current leader first and refuses with 409 while it
  answers, unless the caller passes `"force": true` — "split-brain in one
  word", in the route's own comment, which exists only because a leader can be
  reachable and still be the wrong one.
- The promotion rewrites `shard_nodes`, rotating the new leader to the front
  rather than swapping it, so an unrelated copy is not moved up the queue by a
  promotion it was not part of. The schema is written before the shards are
  reopened, because the schema is what a restart reads.
- The new placement is then pushed to every reachable peer with
  `PUT /v1/indices/{index}/_schema`, which accepts a change to `shard_nodes`
  and refuses any other difference. A peer that could not be told is reported
  as skipped, with the note that it will still believe the old leader leads
  until it restarts.
- **In Kubernetes, the operator decides when.** `operator/src/failover.rs`
  watches pods and calls that route. Outside Kubernetes, nothing does.

### What is still missing

Nothing reconciles the writes a demoted leader took and the new leader never
received. In the shared-log mode they are in the partition, fenced, and
permanently unapplied. In the shard-copy mode they are in the old leader's
local index and log, and when it comes back as a follower it is simply sent the
new leader's log from wherever it is — its divergent writes are neither
replayed nor reported. There is no resync, no divergence detection, and no
tooling to find what was lost.

### Object-storage replication

**Chosen:** a second mode, off by default, turned on with
`--replication-repo <name>`. The node leading a shard writes its segments
to a bucket as numbered generations; every other node polls the bucket and
opens what it finds. Nothing is pushed and nothing is waited for.

This is the architecture Quickwit is built on, and the reason to offer it
is that the default mode's cost structure is wrong for a large class of
workloads. Synchronous push makes a write cost a round trip per copy and
makes a copy a whole machine holding a whole shard whether or not anyone
reads from it. For logs, metrics, traces and archives -- where the data is
large, the write rate is high, and nobody needs to read their own write
from a different node a millisecond later -- that is paying for a
guarantee the workload does not use.

**Why the listing is the metadata.** A generation is `gen-` followed by
the log offset it covers, zero-padded to twenty digits, and the newest
generation is the last entry of a bucket listing. There is no metastore
and no pointer object.

Quickwit has a metastore (Postgres, or a file) because it tracks far more
than "what is the newest split": split lifecycle, merges, deletions,
per-index checkpoints across many indexers. Wagon's publisher is one leader
per shard publishing whole-shard generations in offset order, which is
exactly the amount of state a sorted listing already holds. Adding a
metastore would add a second source of truth, a thing that can disagree
with the bucket, and an operational dependency -- for a question the
bucket can already answer.

*Rejected: a `latest` pointer object.* It would turn a LIST into a GET,
which is cheaper, and this mode's standing cost is one LIST per followed
shard per poll. It was rejected because a pointer can name a generation
that was never finished, and recovering from that means validating the
generation anyway. A listing cannot lie: `SnapshotStore::publish` does not
make a generation visible until it is complete, so anything the listing
returns is whole. Correctness over a cheaper poll, with the poll interval
as the dial for the cost.

*Rejected: lexicographic-unsafe ids.* Noted because it is the bug this
scheme is shaped to avoid. `gen-9` sorts after `gen-10`, so an unpadded id
would make a follower restore an older generation over a newer one and
lose documents that had already been published, with no error anywhere. A
unit test asserts the sort order matches the offset order.

**Why whole generations rather than incremental segments.** A follower
fetches the newest generation and reopens the index, which is the same
path a restart takes. It converges on exactly what a fresh node reading
the same bucket would hold.

*Rejected: shipping individual new segments and merging them in.* It
transfers less. It was rejected because it makes a follower's state a
function of its own history -- which segments it happened to receive, in
what order, with which merges applied locally -- so two followers reading
the same bucket could hold different things, and neither would match a
node that started fresh. Debugging that costs more than the bandwidth
saves, and the bandwidth is bounded anyway by the publish interval.

**Why a follower polls rather than being notified.** S3 event
notifications, or a push from the leader, would cut the lag and the LIST
bill. Both were rejected for the same reason: they reintroduce the
coupling the mode exists to remove. A notification path means the leader
must know who the followers are and must do something when one is
unreachable, which is the push mode wearing a hat. Polling means a
follower needs nothing but the bucket -- it can be started, stopped,
replaced or scaled out with no node telling any other node about it,
which is the actual operational win.

**What it costs, stated plainly.** A follower is behind by up to the
publish interval plus the poll interval, and no setting makes that zero,
because the whole saving comes from not waiting. A write acknowledged by
the leader and not yet published is on one machine only -- durable against
a restart, not against losing that disk. Generations are pruned to
`--snapshot-retain`, so a follower that has been away too long takes the
newest rather than the one it wanted.

**Not built:** reading segments from the bucket without downloading them.
Quickwit's searchers fetch byte ranges out of object storage and cache
them, so a searcher needs no local copy of the index at all and can be
scaled to zero. Wagon downloads whole generations, so a follower still
holds a full copy on local disk. The saving here is in the write path and
in not needing the nodes to know about each other -- not yet in storage.
That is the obvious next step and it is not written.

See [replication.md](replication.md#the-other-mode-replication-through-a-bucket).

---

## Consensus, and why Wagon does not implement one

**Chosen: no consensus protocol in the engine. Borrow Kubernetes' instead.**

Raft and Paxos were both considered for the core and rejected. The reasoning is
recorded in two places: `crates/wagon-api/src/routes/cluster.rs` and, at length,
`operator/src/failover.rs`.

> In Kubernetes that agreement already exists. The API server, over etcd, is the
> majority, and this operator is leader-elected through a `Lease` (see
> `leader.rs`): at most one operator process is making this decision at a time,
> and the API server is what enforces that, not a convention. The same API
> server is also the thing that *says* a pod is gone, so the input to the
> decision and the mutual exclusion on acting come from the same consensus.
> That is the whole of the argument, and it is why this module exists here and
> not in the engine.

Three properties of that argument are worth separating, because each is a
reason on its own:

- **The majority already exists.** etcd is a Raft cluster. Running a second one
  inside wagond would mean two quorums with different membership, two failure
  detectors, and two opinions about who is up.
- **The failure detector and the actuator share a quorum.** The thing that says
  a pod is gone and the thing that enforces one-writer-at-a-time are the same
  component. A Raft group inside wagond would have its own view of liveness,
  which could disagree with the one the scheduler is acting on.
- **A wrong decision is much worse than a late one.** The operator blocks the
  entire failover pass on anything it cannot establish — pods it could not
  list, a placement the CRD and the engine do not agree on, a node named in a
  placement that is not a pod of this cluster, a pod it cannot date. "A late
  promotion costs a writer some errors. A wrong one costs a cluster its
  writes." It also never sends `force`: a 409 from wagond means the engine can
  still reach the leader the operator believed was gone, and the engine is
  closer to the question than the operator is.

### Alternatives

**Raft in the engine, one group per shard.** This is what a self-sufficient
distributed search engine does, and it is the correct answer if the goal is to
run anywhere. Rejected because it is a large, subtle component to own — log
replication, snapshots, membership change, pre-vote, joint consensus — in a
project with one author, and because in the deployment target it duplicates
etcd. It would also change the write path: a Raft group per shard replaces both
replication mechanisms above, not just the promotion decision.

**Raft for cluster metadata only** (placement and schemas, with data
replication staying as it is). Not considered in the repo. It would be smaller
than a group per shard and would fix schema propagation as well as promotion —
and it would still be a second quorum beside etcd in the deployment target.

**Paxos.** Rejected for the same reasons as Raft, with the additional one that
the engineering literature and the available Rust implementations are mostly
Raft.

**An external lock service** (etcd or ZooKeeper, used directly by wagond rather
than through an operator). Not considered in the repo. It is more or less what
the Kubernetes path does, without the Kubernetes part, and would make wagond
depend on a service that a single-binary deployment does not have.

### What this costs, stated plainly

**Outside Kubernetes, Wagon has no automatic failover.** Reads fail over to a
copy on their own; writes to a shard whose leader is gone are refused until
something calls `POST /v1/_cluster/promote` — a person, a script, or nothing.
That is the price of this decision and it is not a small one.

It also means the cluster has no membership protocol at all. Peers are static
`--peer id=url` flags checked when an index opens, placement is static in the
schema, and nothing discovers, joins, drains or rebalances. See
[what is left](../FEATURES.md#not-implemented).

---

## Snapshots

**Chosen: a segment-level copy of all three stores, frozen together under the
apply gate, with the log checkpoint written inside the same critical section.**

The procedure, from `wagon-snapshot`'s module docs:

1. Take every `ApplyGate`. Each writer takes its gate around every event, so
   holding it means the writer is *between* events, never inside one. No
   partially-applied event can be captured.
2. Commit the index, then `persist` all three stores into a staging directory.
   Their relative order is now irrelevant — nothing can change underneath them —
   which is the point of doing it this way rather than inventing a persist
   ordering and hoping.
3. Read the checkpoint **from the gate, inside the same critical section**. A
   checkpoint fetched before taking the lock would be a lower bound, and a lower
   bound means replaying events the files already contain.
4. Release the gate. Everything after — fsync, publish, prune — is on immutable
   staged files and holds no lock.

The cost is stated rather than hidden: writes stall for the duration of step 2,
which is why the snapshot interval is a tuning knob and why step 2 does the
minimum possible before the gate is dropped.

A crash mid-snapshot cannot hurt. Locally, the staging directory is one
`SnapshotStore::list` never returns, and the snapshot becomes visible by a
single `rename` after its contents are fsynced: a crash before the rename
leaves an ignored directory and the previous snapshot untouched, a crash after
it leaves a complete snapshot, and there is no third state. In object storage
there is no rename, so completeness is built out of ordering instead: every
file is uploaded before `CHECKPOINT.json`, which goes last, and a snapshot
without a checkpoint is treated as incomplete.

### Why not continuous backup

**Rationale not recorded.** What the design makes visible is that the
ingredients are already there and not wired together: the log *is* a continuous
record, and a checkpoint plus the log tail is exactly what boot replays. What is
missing is log retention policy — a checkpoint retires whole closed segments, so
the log is deliberately pruned to roughly one segment — and a way to ship
segments somewhere as they close. Point-in-time restore would need both. Nobody
has written down whether that was weighed and rejected or simply not reached.

### Why a restore clears the offsets

Recorded verbatim in `tantivy_engine/mod.rs`:

> The offsets in the backup's checkpoint count a log that no longer exists. The
> restored index starts with an empty one, so its first write gets offset 0 —
> which the writer would drop as already applied if it resumed at the offset the
> backup recorded. The write is accepted, acknowledged, and silently never
> indexed.
>
> Clearing them is right rather than merely convenient: a snapshot's files
> already hold everything below its offsets, so a fence of zero against a fresh
> log replays nothing and loses nothing. What the offsets were for was resuming
> against the same log, and there isn't one.

### Why a restore will not restore over a live index

Swapping the files an index is serving from means quiescing it, swapping them
and reopening it, and getting that wrong costs data rather than uptime.
Creating an index is a problem every boot has already solved, so a restore
creates rather than replaces, and rolling an index back is two steps — restore
under another name and move the alias, or delete and restore — with the state
visible at each point.

The restore also stages everything before putting anything where the engine
would find it: a restore that opened the shards it had managed to fetch and
then failed "would leave an index that looked whole and was missing documents,
which is worse than one that is not there".

---

## Object storage: what it can and cannot replace

Three questions get asked as one, usually as "can't we just put it on S3?".
They have different answers, and only the third is interesting.

### Can S3 replication replace replication between nodes?

**No, not for a replica you serve reads from.** A Tantivy index is many
files plus a `meta.json` that names them. S3 replication is asynchronous and
per-object with no ordering between objects, so a destination bucket can
hold a manifest naming a segment that has not arrived, or segments from two
different commits. That is not a lagging replica, it is a corrupt one, and
nothing in the replication tells you which you have.

Replication here is a shared log with monotonic offsets, so a follower's lag
is a number you can read and alert on (see [Replication](#replication)).
That property is the whole point, and object replication does not have it.

**For disaster recovery it is fine**, and [Snapshots](#snapshots) already
cover that case: a snapshot is internally consistent by construction.

### Can the data directory live on S3 Files?

`S3 Files` is NFSv4.1/4.2 on an EFS-backed layer in front of a bucket. In
its favour: writes to the high-performance layer are durable immediately
across three availability zones, file locking exists, and the file system
view is read-after-write consistent.

Against, and these are the ones that decide it:

| | Why it matters here |
|---|---|
| **The bucket is the source of truth on conflict.** The losing local copy is moved to `.s3files-lost+found-{fsid}` and *not* copied to S3 | For a write-ahead log that is silent loss of acknowledged writes |
| **Export to S3 is asynchronous**, batched after 60 seconds of write inactivity, with no documented maximum delay for a file being written continuously | Which a WAL always is |
| **`fsync` semantics are not documented** — neither what a successful return guarantees nor whether ordering is preserved | The durability model is built on exactly that |
| **`mmap` is not documented either way** | Tantivy memory-maps its index files |
| **Atomic rename is not guaranteed.** On the bucket side the docs say the opposite: a rename is a copy plus a delete, and both names are visible until it completes | Publishing a segment relies on rename |
| Advisory locks only; no hard links | |
| `fsync` is metered as a metadata operation with a 4 KiB minimum | A node running `--wal-sync always` pays per write |

Three of those are undocumented rather than known-bad, so this is not
"impossible" — it is **unknown in exactly the places where being wrong is
silent**. Anyone who wants it should prove `fsync`, `mmap` and `rename` on a
real mount first; the crash tests in `crates/wagon-ingest/tests/` are the
tool for it.

### The idea actually worth taking

Not a filesystem shim: **immutable segments on object storage, with
stateless nodes that cache them.** Quickwit does this with Tantivy already —
a split *is* a Tantivy index, shipped with a hotcache so a searcher can open
it over high-latency storage, and nodes hold nothing, so adding one is
subsecond.

What it would buy is large and specific:

- Shard relocation stops being a copy. Today it is a cold move with writes
  refused; it would become a metadata change.
- Any node could serve any shard, which is most of what a rebalancer is.
- Storage cost falls by an order of magnitude for cold data.

**What it collides with is the reason this engine exists.** A counter bump
is 0.05 ms because the counter is a local mmap'd column, and a round trip to
object storage is tens of milliseconds. So counters and the write-ahead log
stay local and only the immutable index segments move. That is a real
design rather than a compromise — but it is a different engine from the one
in `main`, and should be understood as such before anyone starts.

Nothing here is scheduled. It is written down so the next person asking gets
the reasoning rather than an opinion.

## Password and key hashing

**Chosen: argon2id for user passwords, SHA-256 for API keys.** Both comparisons
constant-time.

The reasoning, from `crates/wagon-auth/src/secret.rs`, is entirely about the
entropy of the secret:

A **user password** is chosen by a person, so its entropy is low and an
attacker holding the credentials file can guess at it. The cost per guess is
the defence, so it gets argon2id — slow and memory-hard by design.

An **API key** is generated from 256 bits of operating-system randomness
(`rand::rngs::OsRng`, the platform CSPRNG directly, so a forked or restored
process cannot repeat a key another one issued). There is no guessing attack to
slow down: an attacker would need 2^255 tries on average whatever the hash
costs. So it gets SHA-256.

### Why not argon2 on API keys

Because it would buy nothing and cost everything. The comment is specific: "at
argon2's default parameters it would put a hard ceiling of a few hundred
requests a second on the whole server". A key has no guessing attack to slow
down, so the slowness is pure loss. This is the clearest case in the codebase
of resisting a choice that would read as more secure and measurably is not.

### Why not bcrypt or scrypt for passwords

**Rationale not recorded** as a comparison; argon2id is simply what is used.
The standard argument applies and is consistent with the code's framing: bcrypt
is CPU-hard but not memory-hard, so a GPU or ASIC attacker gets a much better
rate per unit of cost than the defender does; scrypt is memory-hard but has
coupled time and memory parameters, where argon2id separates them and is the
Password Hashing Competition winner. Nothing in the repo says this was weighed.

### The side-effects that are documented

- **A nonexistent user costs the same as a wrong password.**
  `waste_time_like_a_verification()` verifies a real argon2 hash of a fixed
  password and returns false. Without it, "no such user" returns in
  microseconds while "wrong password" takes argon2's full cost, and the
  difference tells an attacker which usernames are real.
- **Argon2's slowness is itself an attack surface.** A flood of distinct wrong
  passwords is an efficient way to use up every core, and the verification
  cache cannot help because no guess repeats. So Wagon caps how many verify at
  once and answers **429, not 401** — a client told 401 would go and fetch new
  credentials it does not need.
- **A verified credential is cached for 60 seconds**, keyed on
  `SHA-256(len(principal) || principal || secret)` — length-prefixed so that
  `("ab","c")` and `("a","bc")` cannot collide, and hashed rather than kept so a
  memory dump does not hand over live passwords. This is why turning
  authentication on costs Wagon 5% of its query throughput and OpenSearch 11%
  ([comparison.md](comparison.md)). It is also why a password removed from the
  credentials file keeps working for up to a minute.
- **A malformed stored hash is a failed verification, not an error that lets
  the request through.** A credentials file somebody has truncated or
  hand-edited must not become a way in.

---

## Rate limiting

**Chosen: a token bucket per caller.** `crates/wagon-api/src/ratelimit.rs`.

Tokens refill at `--rate-limit-rps` a second and a request spends one.
`--rate-limit-burst` is what accumulates while a caller is quiet, defaulting to
one second's worth, with a floor of 1 — "a burst below one would refuse the
very first request of an idle caller, which is never what anyone configuring
this meant".

The caller is the authenticated user or API key, not the address: behind a load
balancer every request arrives from one address, and a per-address bucket would
be one bucket for everybody. With no credentials file there are no identities,
so the address is used.

The `Retry-After` on the 429 is computed from the refused caller's bucket —
how long until it holds one token, rounded up to a whole second and never
zero. It was the literal `1` for a long time, and the literal happened to be
right, because `--rate-limit-rps` is a whole number of requests a second and
one token is therefore never more than a second away. Deriving it is still
worth the six lines: a constant that is right by coincidence stops being right
the moment the refill changes, and nothing would have failed to tell us.

It is off by default. There is no default number because "the right number
depends entirely on the deployment, and a default that guessed wrong would turn
working clusters into ones returning 429 after an upgrade".

### Why a token bucket

Recorded, in terms of what the burst is for: "a client that is idle and then
sends twenty requests at once is not punished for the shape of its traffic,
only for its average". That is precisely the property a token bucket has and
the alternatives do not.

### Alternatives

**Fixed window.** Not named in the repo, and the burst argument above is the
case against it: a fixed window admits a double burst across a window boundary
and refuses a legitimate burst inside one.

**Leaky bucket.** **Rationale not recorded.** A leaky bucket shapes output to a
constant rate: it smooths a burst by queueing it rather than admitting it. That
is the right algorithm for an egress path and the wrong one for an ingress
guard, because queueing a request a node cannot afford is the resource
exhaustion the limit exists to prevent — the request has to be refused, not
delayed.

**Sliding window.** **Rationale not recorded.** It is more accurate than a
token bucket at window edges and costs a per-caller log or a weighted
approximation. The token bucket here is two floats and an `Instant` per caller,
which is what makes it cheap enough to sit in front of every request.

### The bound nobody asks about

The bucket map is capped at 65,536 entries, because a flood from many keys is
exactly what an unbounded map looks like. On reaching the cap, the limiter first
drops every bucket that has had time to refill completely — those callers are at
their full allowance, so forgetting them changes nothing about what they may do
next. If everyone is mid-burst it **refuses** rather than grows, because
admitting the request would hand an attacker with many keys an unbounded map,
which is the resource being protected.

---

## Query cost limiting

**Chosen: both. Refuse before running, *and* run under a deadline.** They stop
different things.

### Refusing before running

`crates/wagon-core/src/limits.rs` checks the *shape* of a request before any of
it runs:

| Limit | Default | Flag |
|---|---:|---|
| `max_size` / `max_from` | 10,000 | `--max-search-size` |
| `max_clauses` | 1,024 | `--max-clauses` |
| `max_agg_buckets` | 65,536 | `--max-agg-buckets` |
| `max_depth` | 20 | |
| `max_terms` | 65,536 | |
| `max_inner_hits` | 100 | |
| `max_pattern_len` | 1,000 | |
| `max_sort_keys` | 16 | |

`--no-cost-limits` removes all of them.

The reason a deadline is not enough is the whole of the argument, and the module
says it:

> A `terms` filter with a million values, a `bool` with a hundred thousand
> clauses, a `size` of two billion, a `cardinality` aggregation over a
> near-unique field: each is legal, each allocates in proportion to what it asks
> for, and none of them is stopped by a deadline until the memory has already
> been taken. The deadline ends the request; it does not give back the gigabyte.

The numbers are Lucene's and Elasticsearch's where they have one — 1,024 clauses
and 65,536 buckets are theirs — "because a caller porting a working query should
not discover a lower ceiling here". That is a compatibility decision, not a
tuning one.

### The deadline during

`SearchRequest.timeout_ms`, defaulting to `--search-timeout-ms` (5,000). The
collector checks the clock every N documents and, past the deadline, stops and
sets `timed_out: true` rather than erroring — partial results, which is how
callers of other engines expect a search timeout to behave. There is a second,
outer `tokio::time::timeout` at the deadline plus 100 ms, as a backstop for an
engine that overruns; it returns the same shape.

### Why both

A ceiling bounds what a request may *ask for*; a deadline bounds what an
accepted request may *take*. Neither subsumes the other. The gap between them is
stated in [SECURITY.md](../SECURITY.md) rather than papered over: "what none of
that bounds is a query that is within every limit and still expensive, so a
caller who is permitted to search can still make a node work hard". Resource
exhaustion through expensive-but-valid queries is bounded, not solved.

### Alternatives

**A deadline alone** — Elasticsearch's `timeout`. Rejected, for the allocation
reason above.

**A cost model that scores a query and budgets against it** — nothing weighs an
expensive request more heavily than a cheap one, and the rate limit counts
requests, not work. **Not considered in the repo**, and listed in
[FEATURES.md](../FEATURES.md#not-implemented) as absent.

---

## Async runtime and the blocking boundary

**Chosen: axum and Tokio on the request path; every engine call on
`spawn_blocking`.**

```rust
/// Run engine work off the async runtime. The engine is synchronous and may
/// block on a lock, a commit or `wait_for_offset`.
pub async fn blocking<T, F>(f: F) -> ApiResult<T>
```

Every handler that touches the engine goes through it: search, count, get,
bulk, snapshot, restore, `_cat`, the internal replication endpoints.

### Why

Recorded, briefly, in the comment above. The engine is synchronous by
construction and the things it blocks on are not avoidable by making it async:

- **A lock.** The `ApplyGate` is held across an apply, and taken by the
  snapshotter. These are `parking_lot` mutexes, not async ones, and making them
  async would mean the single-writer invariant was enforced by a future that
  can be dropped.
- **A commit.** `wait_for_commit` for read-your-writes blocks on a condvar until
  the writer commits.
- **`wait_for_offset`.** `refresh=wait_for` blocks until the writer has got
  there.
- **mmap page faults.** Tantivy reads through `MmapDirectory`. A page fault on a
  cold segment is a synchronous disk read that no runtime can yield around; on
  an async worker it stalls every other task on that thread.

A search is CPU-bound work of between a fraction of a millisecond and several
milliseconds. Running it on an async worker thread would block that worker for
its whole duration, and with `--search-threads 1` (the default, one core per
query, throughput coming from answering many at once) a handful of concurrent
searches would occupy every async worker and stall the accept loop, the
timeouts, and the replication pushes.

### Alternatives

**Run searches directly in async tasks.** Rejected for the reason above; it is
the standard Tokio failure mode, and the tail-latency effect would land exactly
where [comparison.md](comparison.md) measures Wagon's clearest advantage.

**A dedicated rayon or custom thread pool instead of Tokio's blocking pool.**
**Rationale not recorded.** Tokio's blocking pool is unbounded-ish and grows
under load, where a fixed pool would queue; a fixed pool would also make the
`--search-threads` and `--writer-threads` budgets and the HTTP concurrency one
coherent story instead of three. Nothing in the repo says this was weighed.

**Making the engine async throughout.** Not considered. It would mean async
locks around the single writer and async mmap reads, the second of which does
not exist.

### Where the boundary is not crossed

Fan-out is async: the coordinator's term-statistics trip, the shard searches and
the replication pushes are `reqwest` calls driven with `futures::join_all`, so a
scatter over N nodes is one round trip's latency rather than N. Only the local
engine work inside each of those is on the blocking pool.

---

## Related

- [architecture.md](architecture.md) — the read path and the write path
- [sharding.md](sharding.md) — the measurements behind the sharding section
- [replication.md](replication.md) — what a copy promises
- [comparison.md](comparison.md) — Wagon and OpenSearch, measured the same way
- [adr/](adr/) — the two decision records, both predating the sharding work
