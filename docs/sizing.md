# What it costs to run

How much machine Kaus needs, measured, and how that compares with the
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

| | Kaus | OpenSearch |
|---|---:|---:|
| Memory, as configured | **579 MB** | 2,687 MB at a 2 GB heap |
| Memory, smallest heap that still loaded the corpus | **579 MB** | 1,004 MB at a 512 MB heap |
| Index on disk | **378 MB** | 615 MB |
| Everything on disk | 1,348 MB | 615 MB |

Two honest readings of that table, and they pull in opposite directions.

**Kaus is lighter in memory, by less than it first appears.** Against the 2 GB
heap it is 4.6x lighter, and quoting that would be cheating: OpenSearch takes
the heap you give it whether it needs it or not. Given 512 MB it still loaded
the same million documents, and the gap closes to **1.7x**. That is the number
to plan with.

**Kaus uses more disk, by more than twice.** The inverted index is smaller —
378 MB against 615 — but Kaus also keeps a write-ahead log, a snapshot and the
document bodies, and those take it to 1,348 MB. Part of that is the durability
design rather than waste: every document is written twice on purpose. Part of
it is the memory figure above, bought with disk. It is still disk you buy.

## Memory

Kaus has no configured heap. It takes what the corpus needs and the figure
grows with the corpus:

| Documents | Kaus process footprint |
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

| | Kaus | OpenSearch |
|---|---:|---:|
| Inverted index | 378 MB | 615 MB |
| Write-ahead log, eight streams | 697 MB | not counted in `_stats` |
| Snapshot | 132 MB | — |
| Document bodies (`bodies.dat`) | 145 MB | — |
| **Total on disk** | **1,348 MB** | **615 MB** |

The index row is the comparable pair and Kaus wins it. The total is the one you
provision for, and Kaus loses it.

The write-ahead log is most of the difference, at about 700 bytes a document
for sources averaging 540. It holds every write since the last snapshot, so a
running system with the default five-minute snapshot interval keeps far less
than this run did. OpenSearch's equivalent is the translog, which its `_stats`
store size does not include either, so neither total is really like-for-like.

`bodies.dat` is the other half of the memory story: document bodies live in a
file rather than the heap, which is why the process footprint is 579 MB and
not appreciably more. Memory was bought with disk, deliberately.

What is fair to say: **budget three to four times the index size for a Kaus
data directory.**

## CPU

Indexing, from [throughput.md](throughput.md), on a 64-core machine:

| | docs/s | cores used |
|---|---:|---:|
| One index, one write stream | 34,205 | 1.7 |
| One index, sixteen write streams | 75,212 | 3.9 |
| Sixteen separate indices | 268,380 | 18.5 |

Query-side, Kaus runs one query on one core by design, so query CPU is
concurrency times the per-query cost. On the 50,000-document parity corpus the
median shape costs well under a millisecond; the full table is in
[queries.md](queries.md).

The practical consequence: **Kaus will not use a big machine for writes to one
index.** Nothing above about eight cores is doing indexing work unless you give
it more than one index. Buy cores for query concurrency, not for ingest.

## Sizing a machine

A starting point, not a guarantee, for one index of N documents averaging
roughly 500 bytes:

| | Rule | 10M documents | 100M documents |
|---|---|---:|---:|
| RAM | ~550 B/document, plus 1 GB | ~7 GB | ~56 GB |
| Disk | 3.5x the index, index ≈ 380 B/document | ~13 GB | ~133 GB |
| Cores | 4 for ingest, plus your query concurrency | 8 | 8–16 |

The RAM line is the one that will bite. It is a straight extrapolation from
measurements at 1M and 2M documents, and a straight line through two points is
the weakest kind of claim in this repository. Measure at your own scale before
you buy anything: `cargo run --release -p kaus-docstore --example memcost --
<documents>` fills the real store and reports jemalloc's own
`stats.allocated`, which is the only instrument here that compares layouts
honestly.

Against the same corpus on OpenSearch, expect to configure a heap of roughly
half your document-store figure and to provision machine memory at about twice
that heap.

## What the comparison does not cover

The table at the top is one process against one container on one laptop. It
leaves out everything that actually makes a cluster cost what it costs:

- **Replication.** OpenSearch keeps replicas and fails over by itself. Kaus is
  a single process: an equivalent Kaus deployment is one machine, and an
  equivalent OpenSearch deployment is three. That is a point in Kaus's favour
  on cost and against it on availability, and no memory figure captures either.
- **The JVM in a Docker VM on macOS** against a native Rust process. Different
  filesystems, different schedulers, and `docker stats` counts page cache. The
  memory comparison is generous to neither engine but it is not clean.
- **Neither engine was tuned.** Default merge policies, default JVM flags
  beyond the heap, default Kaus settings.
- **One shard, no replicas** on the OpenSearch side, which is the cheapest it
  can be configured and therefore the hardest for Kaus to beat.

## How these were measured

One million generated documents of ten fields, averaging 540 bytes, written as
newline-delimited JSON. Both engines received the same documents through their
bulk endpoint, 2,000 documents a request, 16 concurrent clients.

Durability was matched deliberately: Kaus ran with `--wal-sync always`, which
fsyncs per bulk request, against OpenSearch's default translog durability of
`request`, which does the same. Run Kaus at its `interval` default instead and
it does less durable work than OpenSearch, and the comparison stops meaning
anything.

Kaus figures are `phys_footprint` from `footprint(1)`, sampled after the load
and after the index had settled. Resident set size was rejected as the
instrument: it under-reported a process holding 850 MB as 26 MB, because macOS
excludes compressed idle pages. OpenSearch figures are `docker stats`
`MemUsage`, which includes page cache.

Disk is `du -sm` over the Kaus data directory, broken down by subdirectory, and
`_stats/store/size_in_bytes` for OpenSearch, which excludes the translog.

The 2,000,000-document row and every CPU figure come from a 64-core Linux
machine, not the laptop; see [throughput.md](throughput.md).
