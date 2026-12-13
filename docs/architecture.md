# Architecture

How Kaus is put together, at three levels of detail. The short version is in the
[README](../README.md); this is the long one.

## High level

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
[docs/performance.md](docs/performance.md).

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

