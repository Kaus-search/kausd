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
| **Kaus 0.2, 16 shards routed** | **42,419** | **11,209** | **3.1** | **5.9** | **477** |
| ↳ same, `--wal-sync interval` | 44,503 | 10,804 | 3.1 | 6.5 | 490 |
| OpenSearch 2.17.1 | 45,058 | 4,421 | 7.7 | 17.5 | 2,559 |

Four runs of this agreed to within a few percent on everything except the
OpenSearch memory figure, which is why that one was changed to resident set.

The two sharded rows were re-measured after the shards were given a shared
write log and a divided writer budget; the rest are as first run. The
unsharded row was re-run at the same time as a control and came back at
62,669 against the 62,409 above, so the rows can be read together. Before
those two changes the sharded row indexed 11,774 a second -- the history is
in [sharding.md](sharding.md), because the first published version of this
table said the collapse was not fixable and that was wrong.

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

### It no longer costs most of the write throughput

42,419 documents a second against 62,669 unsharded -- **0.68x**, and within
6% of OpenSearch. The first version of this table had it at 11,774, a fifth
of unsharded, and said that most of the loss was not understood and the rest
was not fixable. Both halves of that were wrong, and what the gap actually
was is worth writing down:

**Thread oversubscription.** Each shard was handed the whole
`--writer-threads` budget rather than a share of it, so sixteen shards asked
for thirty-two threads on a ten-core machine. Dividing the budget took it
from 11,697 a second to 29,415.

**One log per shard.** A bulk request split sixteen ways ended in sixteen
fsyncs where an unsharded index paid one. Sharing the log took it to 39,761.
Sixteen concurrent writers did not hide this -- they still got 0.20x -- so it
was a workload cost, not an artefact of measuring with one sequential client.

What is left is **commit amplification**: sixteen Tantivy commits a second
against one, each with a fixed cost that does not shrink because the shard
holds a sixteenth of the documents. With commits taken out of it, sixteen
shards reach 1.01x of one shard, so nothing in the engine is now the
constraint -- the remaining 0.32 is the price of keeping sixteen independent
indexes each fresh within a second, and it is paid in disk, not CPU.

The earlier claim that "sixteen fsyncs to one device serialise inside the
device, so there is nothing here to fix" came from a microbenchmark whose
fsyncs were being served out of the APFS cache. Running the same comparison
on a RAM disk settled it: with no real disk, sixteen shards are *1.25x
faster* than one at identical durability. The cost was the disk, and the way
to stop paying it sixteen times was to stop asking for it sixteen times.

## What to take from this

Routed sharding is a read-side win that no longer costs much on the write
side. Against OpenSearch: **2.5x the query throughput, a p95 three times
better, a fifth of the memory, and indexing within 6%**. Against unsharded
Kaus it still gives up 32% of ingest, so a write-heavy workload that never
queries by tenant should stay unsharded -- but that is now a trade worth
weighing rather than a wall.

The honest headline for 0.2 is that **routing is what makes sharding worth
having, and sharing the log is what stops it being expensive.**

## Reproducing

The harness is `scripts/compare-versions.py` with `scripts/load.js`. It needs
`k6` and Docker, builds nothing, and refuses to report a number if any bulk
write failed, if the document count does not match, or if k6 saw a single
failed request.
