# What it costs to run

How much machine Wagon needs, measured, and how that compares with the
OpenSearch it would replace. Every figure here was produced by a run described
in [How these were measured](#how-these-were-measured); none is estimated
except where it says so.

- [The short answer](#the-short-answer)
- [Memory](#memory)
- [Disk](#disk)
- [CPU](#cpu)
- [Sizing a machine](#sizing-a-machine)
- [What the comparison does not cover](#what-the-comparison-does-not-cover)
- [How these were measured](#how-these-were-measured)

## The short answer

One million documents averaging about 540 bytes, both engines on the same
laptop, same corpus, same batch size, both fsyncing per bulk request:

| | Wagon | OpenSearch |
|---|---:|---:|
| Memory, as configured | **579 MB** | 2,687 MB at a 2 GB heap |
| Memory, smallest heap that still loaded the corpus | **579 MB** | 1,004 MB at a 512 MB heap |
| Index on disk | **378 MB** | 615 MB |
| Everything on disk | 1,348 MB | 615 MB |

Two honest readings of that table, and they pull in opposite directions.

**Wagon is lighter in memory, by less than it first appears.** Against the 2 GB
heap it is 4.6x lighter, and quoting that would be cheating: OpenSearch takes
the heap you give it whether it needs it or not. Given 512 MB it still loaded
the same million documents, and the gap closes to **1.7x**. That is the number
to plan with.

**Wagon uses more disk, by more than twice.** The inverted index is smaller —
378 MB against 615 — but Wagon also keeps a write-ahead log, a snapshot and the
document bodies, and those take it to 1,348 MB. Part of that is the durability
design rather than waste: every document is written twice on purpose. Part of
it is the memory figure above, bought with disk. It is still disk you buy.

## Memory

Wagon has no configured heap. It takes what the corpus needs and the figure
grows with the corpus:

| Documents | Wagon process footprint |
|---:|---:|
| 1,000,000 | 579 MB |
| 2,000,000 | 1,094 MB (in a container, 16 write streams) |

That is roughly 550 bytes of resident memory per document for a corpus whose
documents average 540 bytes on the wire, and it is mostly the document store —
the thing that answers `_source`. [throughput.md](throughput.md) and the
measurements behind it go into where that sits.

OpenSearch's figure is the heap you gave it plus roughly 500 MB of JVM and
off-heap overhead:

| Heap given | Container memory | Loaded the corpus |
|---|---:|---|
| 512 MB | 1,004 MB | yes |
| 1 GB | 1,557 MB | yes |
| 2 GB | 2,687 MB | yes |

So the question "how much memory does OpenSearch need" has no single answer:
it needs what you configure, and it will use it. The floor for this corpus was
under 512 MB of heap. For a corpus with heavy aggregations, large field-data
or many shards, it is higher, and the usual guidance of half the machine's RAM
up to about 31 GB exists for good reasons that this one-index test does not
exercise.

## Disk

| | Wagon | OpenSearch |
|---|---:|---:|
| Inverted index | 378 MB | 615 MB |
| Write-ahead log, eight streams | 697 MB | not counted in `_stats` |
| Snapshot | 132 MB | — |
| Document bodies (`bodies.dat`) | 145 MB | — |
| **Total on disk** | **1,348 MB** | **615 MB** |

The index row is the comparable pair and Wagon wins it. The total is the one you
provision for, and Wagon loses it.

The write-ahead log is most of the difference, at about 700 bytes a document
for sources averaging 540. It holds every write since the last snapshot, so a
running system with the default five-minute snapshot interval keeps far less
than this run did. OpenSearch's equivalent is the translog, which its `_stats`
store size does not include either, so neither total is really like-for-like.

`bodies.dat` is the other half of the memory story: document bodies live in a
file rather than the heap, which is why the process footprint is 579 MB and
not appreciably more. Memory was bought with disk, deliberately.

What is fair to say: **budget three to four times the index size for a Wagon
data directory.**

### Vectors, which do not obey that rule

Every figure above is from a corpus with no `dense_vector` field, and a
vector corpus is a different shape: the document bodies stop being the
largest thing and the vectors become it. The numbers here are measured, from
`cargo test -p wagon-query --release --test knn_measure -- --ignored
--nocapture --test-threads=1`, and they are measured on synthetic vectors --
the bytes do not care what the numbers mean, but the build *time* does, so
read that column as indicative.

A build time worth having here even so: a 50,000-vector segment of 768
dimensions takes **17.5 seconds** to build a graph for, down from 325
seconds before the graph was quantised. That is the number that decides how
long a freshly sealed segment answers `knn` by scanning.

Per vector, at 50,000 vectors. **768 is measured now and was extrapolated
before; the extrapolation was wrong in the direction that mattered least and
is replaced anyway.**

| dimensions | the `f32` fast field | the graph file | of that, edges |
|---:|---:|---:|---:|
| 64 | 256 B | 236 B | ~168 B |
| 256 | 1,024 B | 427 B | ~167 B |
| 768 | 3,072 B | 923 B | ~151 B |

**The graph stores `i8`, one byte a dimension plus a four-byte scale a
vector.** It did not when this table was last written, and the same three
rows then read 424 B, 1,191 B and 3,190 B — so the graph is 1.8x, 2.8x and
3.5x smaller than it was, and at every dimension above 64 it is now smaller
than the column it indexes. [vector-search.md](vector-search.md) has the
scheme, what it cost in recall (0.000 to 0.013 recall@10) and why the fast
field is deliberately *not* quantised with it.

The edges are what is left on top of the codes, at roughly 150–170 bytes a
node whatever the dimension. That is 68% on top of a 64-dimension code and
18% on top of a 768-dimension one: the structure stopped being noise when
the vectors it indexes got four times smaller.

**The graph still holds its own copy of the vectors**, so a vector field
with a graph costs its `f32` fast field *plus* an `i8` copy. Budget **about
a third again on top of the vector data on disk**, and that third in
resident memory, because a loaded graph is on the heap rather than mapped
while the fast field is mapped. At a million 768-dimension vectors that is
3 GB of fast field and 0.9 GB of graph, of which the 0.9 GB is the resident
part — against 3.2 GB resident before quantisation.

**That is the part of [issue #43](https://github.com/wagondb/wagondb/issues/43)
that is done and the part that is not.** The resident cost fell by 3.5x. The
3 GB of `f32` fast field did not move, and quantising *it* is a different
decision: that column is the brute-force oracle every recall figure in
[vector-search.md](vector-search.md) is measured against, and the exact
answer the graph's candidates are rescored with. Nothing here is
extrapolated from a non-vector corpus, and nothing here has been measured at
a million vectors either -- the largest run behind this table is 50,000.

## CPU

Indexing, from [throughput.md](throughput.md), on a 64-core machine:

| | docs/s | cores used |
|---|---:|---:|
| One index, one write stream | 34,205 | 1.7 |
| One index, sixteen write streams | 75,212 | 3.9 |
| Sixteen separate indices | 268,380 | 18.5 |

Query-side, Wagon runs one query on one core by design, so query CPU is
concurrency times the per-query cost. On the 50,000-document parity corpus the
median shape costs well under a millisecond; the full table is in
[queries.md](queries.md).

The practical consequence: **Wagon will not use a big machine for writes to one
index.** Nothing above about eight cores is doing indexing work unless you give
it more than one index. Buy cores for query concurrency, not for ingest.

## Under load

Everything above is a node at rest. What decides the size of the machine you
buy is what happens to it during a burst, because an engine whose memory
triples at peak has to be bought for the peak, all year.

Reproduce it with `scripts/bench-load.py`, which is what produced this table:

```
wagond --data-dir /tmp/bench --addr 127.0.0.1:9200 &
python3 scripts/bench-load.py --docs 200000 --cycles 12
```

200,000 documents of keyword, date, boolean and `rank_feature` fields -- a
filter-and-rank workload with no full-text search -- on a 10-core laptop,
one process, one shard, no replicas:

| phase | threads | q/s | p50 | p99 | peak RSS | errors |
|---|---:|---:|---:|---:|---:|---:|
| empty node | | | | | 13.7 MB | |
| after indexing | | | | | 223.7 MB | |
| steady | 2 | 123 | 17.6 ms | 23.2 ms | 228.4 MB | 0 |
| **spike (16x)** | 32 | 349 | 87.3 ms | 239.0 ms | **290.7 MB** | 0 |
| recovery | 2 | 118 | 18.4 ms | 24.5 ms | 290.8 MB | 0 |

**A 16x spike costs about a quarter more memory, not a multiple.** 228 MB to
291 MB. Latency rises while it lasts -- p99 23 ms to 239 ms -- and returns to
24.5 ms as soon as it passes, with nothing shed and no request refused. There
is no heap to have sized wrong beforehand and no collector to pay afterwards.

### Does it come back?

A single spike cannot tell you. Twelve consecutive spikes with the write path
saturated -- 28 readers and 4 writers, the writers overwriting existing ids so
the corpus cannot grow -- can:

| | settled RSS |
|---|---:|
| first 3 cycles, average | 377.5 MB |
| last 3 cycles, average | 259.9 MB |
| **drift** | **-117.7 MB** |
| idle, 25 s after the last | 181.2 MB |

Memory rises for four cycles and then falls, which is merges compacting the
segments the overwrites produced. The drift is negative: it ends lighter than
it started, and lighter again once idle. Document count at the end was still
exactly 200,000, which is the check that makes the number mean anything --
a benchmark that appends while it measures is measuring its own data growth,
and that looks precisely like a leak.

Run-to-run variation is real: a second run of the same test on the same
machine gave +34% for the spike and -74 MB of drift. The magnitudes move; the
signs do not.

### What this does not show

One process, one shard, no replicas, synthetic data, a laptop. Nothing here
says anything about a node under memory pressure from a corpus larger than
RAM, which nobody has run. A cluster doing replication and failover is doing
work this is not.

## Sizing a machine

A starting point, not a guarantee, for one index of N documents averaging
roughly 500 bytes:

| | Rule | 10M documents | 100M documents |
|---|---|---:|---:|
| RAM | ~550 B/document, plus 1 GB | ~7 GB | ~56 GB |
| Disk | 3.5x the index, index ≈ 380 B/document | ~13 GB | ~133 GB |
| Cores | 4 for ingest, plus your query concurrency | 8 | 8–16 |

The RAM line is the one that will bite, and it no longer has to. It is a
straight extrapolation from measurements at 1M and 2M documents, and a
straight line through two points is the weakest kind of claim in this
repository.

It also assumes an unbounded document store, which is the default but need not
be. The ~550 B/document above is with bodies resident; compacted to disk the
record alone is 130 B; and with a resident cap set it stops being a rate
altogether — measured flat at 8 MB across corpora of 300 thousand, 1 million
and 2 million documents. See [memory.md](memory.md), which also explains what
the cap costs and why it is off by default. The inverted index is
memory-mapped in every case and was never counted here. Measure at your own scale before
you buy anything: `cargo run --release -p wagon-docstore --example memcost --
<documents>` fills the real store and reports jemalloc's own
`stats.allocated`, which is the only instrument here that compares layouts
honestly.

Against the same corpus on OpenSearch, expect to configure a heap of roughly
half your document-store figure and to provision machine memory at about twice
that heap.

## What the comparison does not cover

The table at the top is one process against one container on one laptop. It
leaves out everything that actually makes a cluster cost what it costs:

- **Replication.** OpenSearch keeps replicas and fails over by itself. Wagon is
  a single process: an equivalent Wagon deployment is one machine, and an
  equivalent OpenSearch deployment is three. That is a point in Wagon's favour
  on cost and against it on availability, and no memory figure captures either.
- **The JVM in a Docker VM on macOS** against a native Rust process. Different
  filesystems, different schedulers, and `docker stats` counts page cache. The
  memory comparison is generous to neither engine but it is not clean.
- **Neither engine was tuned.** Default merge policies, default JVM flags
  beyond the heap, default Wagon settings.
- **One shard, no replicas** on the OpenSearch side, which is the cheapest it
  can be configured and therefore the hardest for Wagon to beat.

## How these were measured

One million generated documents of ten fields, averaging 540 bytes, written as
newline-delimited JSON. Both engines received the same documents through their
bulk endpoint, 2,000 documents a request, 16 concurrent clients.

Durability was matched deliberately: Wagon ran with `--wal-sync always`, which
fsyncs per bulk request, against OpenSearch's default translog durability of
`request`, which does the same. Run Wagon at its `interval` default instead and
it does less durable work than OpenSearch, and the comparison stops meaning
anything.

Wagon figures are `phys_footprint` from `footprint(1)`, sampled after the load
and after the index had settled. Resident set size was rejected as the
instrument: it under-reported a process holding 850 MB as 26 MB, because macOS
excludes compressed idle pages. OpenSearch figures are `docker stats`
`MemUsage`, which includes page cache.

Disk is `du -sm` over the Wagon data directory, broken down by subdirectory, and
`_stats/store/size_in_bytes` for OpenSearch, which excludes the translog.

The 2,000,000-document row and every CPU figure come from a 64-core Linux
machine, not the laptop; see [throughput.md](throughput.md).
