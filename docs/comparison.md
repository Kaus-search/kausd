# 0.1, 0.2 and OpenSearch, on the same corpus

Three questions, and the third is the one that decides whether 0.2 was worth
building:

1. Did sharding cost the unsharded engine anything? (No.)
2. What does routed sharding buy? (Queries.)
3. What does it cost? (Writes, badly.)

## How this was measured

200,000 documents over 16 tenants, the same corpus and the same queries for
every engine. The query is a three-clause `bool` over two text fields,
narrowed to one tenant: by a `term` filter where there is no routing, and by
routing where there is. Both return the same documents.

Query load is driven by **k6** at 40 virtual users for 15 seconds. The first
version of this harness was Python with a thread pool, and it was wrong:
CPython serialises bytecode, so it flattened at about 5,500 requests a second
regardless of engine or concurrency, and was measuring itself. The giveaway
was that throughput did not move between 4 and 80 threads but climbed
immediately when the same work ran in separate processes. Any HTTP benchmark
that does not check this is probably reporting its client.

Durability is matched: Kaus with `--wal-sync always`, OpenSearch at its
default `translog.durability: request`. Both fsync per request. OpenSearch
runs one shard, no replicas, with a 2 GB heap.

Memory is resident set on both sides: the kausd process, and the OpenSearch
container. An earlier version of this read JVM heap used for OpenSearch, which
is worthless for comparison -- it is sampled after the run and swings with
whenever the collector last ran, reporting 1,126 MB and 260 MB on two runs of
the same workload. Resident set is what the machine has to find.

## The numbers

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| Kaus 0.1 | 62,286 | 3,887 | 8.1 | 22.1 | 335 |
| Kaus 0.2, unsharded | 62,409 | 3,807 | 8.3 | 23.6 | 381 |
| **Kaus 0.2, 16 shards routed** | **11,774** | **9,626** | **3.5** | **7.3** | **483** |
| ↳ same, `--wal-sync interval` | 16,696 | 10,753 | 3.0 | 6.8 | 476 |
| OpenSearch 2.17.1 | 45,058 | 4,421 | 7.7 | 17.5 | 2,559 |

Four runs of this agreed to within a few percent on everything except the
OpenSearch memory figure, which is why that one was changed to resident set.

### Sharding cost the unsharded path nothing

0.1 and 0.2 unsharded are the same engine to within run-to-run noise: 62,286
against 62,409 indexing, 3,887 against 3,807 queries, across four runs. The
`Shards` indirection every read and write now passes through does not show up,
which is the result that had to hold before any of the rest mattered.

### Routed sharding is worth 2.2x on queries, and more on tails

Against OpenSearch: **2.2x the query throughput**, **p95 of 7.3 ms against
17.5**, on **5.3x less memory** -- 483 MB against 2,559. Against its own
unsharded self: 2.5x the throughput and a p95 3.2x better.

The tail is the more interesting half. A routed query searches a sixteenth of
the corpus and merges nothing, so there is far less for a slow query to be
slow about.

### It costs most of the write throughput

11,774 documents a second against 62,409 unsharded — **5.3x slower**, and
3.8x slower than OpenSearch, which is the one column where 0.2 sharded loses
to everything including itself.

Part of this is understood. Every shard is a complete index with its own
write-ahead log, so a bulk request split sixteen ways ends in sixteen fsyncs.
They used to run in sequence and now overlap, which is worth 23% where the
disk is not the wall. It does almost nothing with `--wal-sync always`, because
sixteen fsyncs to one device serialise inside the device. The CPU numbers say
the same thing: the slowest configuration burns 33% of one core while the
unsharded index that is twice as fast burns 47%. Nothing is CPU-bound; it is a
process waiting on a disk.

**Part of it is not understood.** Relaxing the sync recovers much more at
small scale than large: 50,000 documents over sixteen shards go from 16,612 to
47,066 a second with interval syncing, but 200,000 only reach 16,696. So
something beyond fsync degrades sharded writes as the corpus grows — most
likely each shard running its own segment merges — and that has not been
chased down. It is written here rather than left out, because the 200,000
figure is the one in the table.

## What to take from this

Routed sharding is a read-side win bought with write throughput. For a
workload that queries far more than it writes and partitions cleanly — the
tenant-per-shard shape this measures — that is a good trade: 2.2x the queries
of OpenSearch on a fifth of the memory. For a write-heavy workload it is the
wrong tool, and unsharded Kaus is both simpler and 5.3x faster at ingest.

The honest headline for 0.2 is not "faster". It is **faster at the thing it
was built for, slower at the other thing, and the table says which is which.**

## Reproducing

The harness is `scripts/compare-versions.py` with `scripts/load.js`. It needs
`k6` and Docker, builds nothing, and refuses to report a number if any bulk
write failed, if the document count does not match, or if k6 saw a single
failed request.
