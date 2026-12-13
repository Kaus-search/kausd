# Architecture

How Kaus is put together, at three levels of detail. The short version is in the
[README](../README.md); this is the long one.

## High level

One process, one machine, three stores per shard — and one shard per index unless
the schema says otherwise ([Shards](#shards)). Every mutation — a document, a
counter bump, a delete — becomes an event in an ordered log, and **one writer per
shard** applies it. Nothing in the engine needs retry-on-conflict, because nothing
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

## The read path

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
[benchmarks.md](benchmarks.md).

## The write path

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


## Shards

Everything above describes one index. Since 0.2 an index can be several, under
one name, in the same process.

A schema that declares `shards: N` opens N complete Tantivy indices in
`indices/<name>/shard-0` … `shard-N-1`, each with its own write-ahead log,
writer, doc store, counters and snapshotter. `shards: 1`, the default, is the
unsharded engine unchanged — same directory, same name, no routing and no
merging anywhere on either path. Nothing above this section is different for
it.

A document's shard is `FNV-1a(routing key) mod N`, where the routing key is the
value of `routing_field` or, where none is declared, the document's id. FNV-1a
rather than Rust's `DefaultHasher` because the result has to be the same in
every process and every release: it decides where a document lives, so a
hasher that is allowed to change its mind would strand data.

### Reading

```
                    ┌─ with ?routing=k ──► shard FNV(k) mod N ──► ordinary search
  search ───────────┤
                    └─ without ────────► every shard ──► merge by score
                                              │
                                    summed collection statistics
```

A **routed** search is an ordinary single-index search. It costs what the
unsharded engine costs and does everything the unsharded engine does.

A **scattered** search asks every shard for `from + size` and merges by score,
breaking ties on id. Each shard is given the collection statistics of all of
them — `Bm25StatisticsProvider`, summed — so a term is weighed against the whole
corpus rather than against the sixteenth of it that one shard happens to hold.
Without that, scores from different shards are computed on different scales and
merging them orders the results wrongly; with it, sharded scores match unsharded
ones to 1e-4 (`crates/kaus-index/tests/global_idf.rs`).

Aggregations, collapse, an explicit sort and cursors refuse on a scattered
search and work on a routed one. None can be merged correctly from each shard's
*finished* results: an average has lost its count, terms buckets have lost the
tail each shard trimmed, a collapse can return one group twice, and a cursor
describes a position in one reader. Each could return a plausible number
instead, which is the worst outcome available, because nothing downstream can
tell it is wrong.

A get by id asks every shard, because with a routing field the id alone does not
say where the document is. Explain does the same, for the same reason.

### Writing

A batch is bucketed by shard and the buckets run on their own threads, so a bulk
request waits for the slowest shard rather than the sum of them. A delete is
scattered — the id does not say which shard holds it — and succeeds if any shard
had the document.

This is where sharding costs something, though less than this page once said.
The shards of an index share one write-ahead log per write stream, so a request
is one append run and one flush however many shards it touched, and the
`--writer-threads` budget is divided between the shards rather than handed to
each of them. What is left is commit amplification: sixteen independent indices
each fresh within a second is sixteen Tantivy commits a second against one, and
the fixed cost of a commit does not shrink because the shard holds a sixteenth
of the documents. It is paid in disk rather than CPU, and it is the honest
price of local sharding. [sharding.md](sharding.md) has the measurements and
the two mistakes that preceded them.

### What is still one shard

Adding a field rebuilds the index into a staging directory and swaps it over the
live one, and on a sharded index that directory holds every shard. Doing it
properly means rebuilding each shard and swapping them together, with a
half-finished swap recoverable on boot. Until then it refuses, and says so.

### Across machines

The same shards can live on different nodes. An index's `shard_nodes` names the
node holding each one, each node is started with `--node-id` and a `--peer
id=url` for every other, and a node opens only the shards named for it. A
request carrying a routing key may arrive anywhere: one that routes elsewhere
is forwarded to the node that holds the shard, one hop and never two, and the
answer comes back unchanged.

A search with no routing key makes the node it reached the coordinator. It asks
every node for the shards that node holds and merges the answers, and it makes
two round trips rather than one so that the term statistics can be summed
across the cluster first — the same `Bm25StatisticsProvider` substitution as
above, one network hop further out. `search_type=query_then_fetch` declines the
first trip. A shard whose node does not answer is tried on another copy, and a
shard with no copy left makes the search fail rather than silently return
fewer documents; `allow_partial_search_results=true` asks for the incomplete
answer instead, marked `timed_out`.

A shard can name several nodes, the first leading it and the rest holding
copies that a write reaches before the client is answered. Nothing promotes a
copy when the leader goes: that needs agreement among a majority of nodes, and
there is no component here that provides one. Reads fail over, writes to that
shard wait for an operator. [sharding.md](sharding.md) and
[replication.md](replication.md) go through both.

What is still missing is everything that would make this a cluster rather than
a placement: rebalancing, promotion, and a schema that propagates. That is 1.0.
