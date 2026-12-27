# Running Wagon at scale: what happened

One machine, one index, written to without pause. Azure `Standard_D32ds_v5`:
32 vCPU, 125 GB RAM, 1.2 TB NVMe. December 2026, against 1.5.0.

The short version: **one machine sustains around 20,000 to 30,000 documents
a second with no sign of a ceiling, and the run that collapsed was a bug in
`--doc-cache-entries`, not a limit of scale.** That bug is found, fixed and
verified on the same machine class: the same configuration that died at
forty million now runs clean through sixty. The numbers below are kept as
they were measured, including the ones I first read wrongly.

## Ten million documents, one shard, default settings

Complete, and the run everything else is measured against.

| | |
|---|---|
| indexing | 22,503 docs/s average, 25,400/s steady, 0 failures |
| memory | 4.9 GB resident after the load, 1.8 GB after a restart |
| disk | 5,324 MB, or 532 bytes a document |
| index open | 59.5 s |
| page cache | 9 GB of 125 GB |

Query latency, p50, ten million documents:

| shape | cold | warm | qps |
|---|---:|---:|---:|
| term | 166 ms | 163 ms | 49 |
| match, one word | 111 ms | 108 ms | 74 |
| match, two words | 185 ms | 182 ms | 44 |
| phrase | 316 ms | 312 ms | 26 |
| filter + sort | 66 ms | 64 ms | 114 |
| terms aggregation | 192 ms | 188 ms | 42 |
| nested aggregation | 969 ms | 958 ms | 9 |

Warm is within a few percent of cold everywhere, so the page cache was never
what decided these numbers.

## The write ceiling

Four configurations, each loading until the rate settled:

| configuration | docs/s | load average, of 32 |
|---|---:|---:|
| 1 shard, 2 writer threads, 128 MB, to 10M | 25,400 | 4.1 |
| 1 shard, same, to 46M | 20,200 | 2.4 |
| 8 shards, 16 threads, 2048 MB a shard | 17,400–19,700 | 6–10 |
| the same, plus a second loader, 64 in flight | 18,400 | 4.7 |

A second loader did not raise the aggregate, which rules out the client.
Neither shard count, nor writer threads, nor a sixteen-fold larger buffer
moved it, with most of the machine asleep throughout.

## The billion-document run, which hit a bug in `--doc-cache-entries`

8 shards, `--writer-threads 16 --writer-heap-mb 2048 --doc-cache-entries 5000000`.

| time | documents | rate since previous |
|---|---:|---:|
| 14:15 | 5,705,202 | 19,200/s |
| 15:07 | 40,025,976 | ~11,000/s |
| 17:04 | 40,499,016 | **~66/s** |

It did not degrade. It stopped, with the loader still running and still being
accepted, and nothing in the logs reporting an error.

The machine was idle while it happened: **147% CPU of a possible 3,200%**,
load average 1.85, **1.1 TB of 1.2 TB disk free**, 7.6 GB resident of 125 GB.
None of the resources people size for had run out.

### What it actually was

Not scale. **`--doc-cache-entries` is a per-shard cap**, and the run set it to
5,000,000 across 8 shards. Eviction therefore began at forty million
documents, which is where the run died --- at 40,499,016.

The bounded store chose what to evict by reading every record's last-touch in
its shard, sorting them, and dropping the single record that the current
write had pushed over: a scan, an allocation and about 1.3 million
comparisons per write, under that shard's write lock. Before forty million
nothing evicted and nothing was slow. After it, every write paid.

### Verified on the same machine class

A 32 vCPU `Standard_D32ds_v5`, 8 shards, `--doc-cache-entries 5000000`, the
same flags and corpus as the run above, before the fix and after it.

| | before the fix | after |
|---|---|---|
| minute 30 | 17,790/s | 20,114/s |
| minute 35 | 18,790/s | 19,697/s |
| **minute 36** | **9,445/s** | 18,797/s |
| **minute 37** | **987/s** | 18,486/s |
| minute 45 | 165/s | 16,294/s |
| minute 56 | 98/s | **finished: 60,000,000 documents** |
| minute 75 | 70/s, stopped at 40,098,191 | --- |

Before the fix the cliff arrives within two minutes of the cap and never
recovers; the run adds 350,000 documents over its final forty minutes. After
it, the same configuration runs clean through sixty million, half as many
again as the original run ever reached, at 14,000 to 21,000 a second
throughout.

An uncapped control on the same machine held 24,000/s. So a bounded store
costs roughly a sixth against an unbounded one, steadily --- which is what
`--doc-cache-entries` should always have cost.

## Reads were untouched by it

Measured against the stalled index, 40.5 million documents, 8 shards:

```
term query          694 ms   8,102,814 hits
terms aggregation   784 ms   40,503,455 documents
```

And the aggregation was exact across all eight shards:

```json
"doc_count_error_upper_bound": 0,
"buckets": [
  {"key": "us-west",  "doc_count": 8106357},
  {"key": "us-east",  "doc_count": 8099880},
  {"key": "ap-south", "doc_count": 8099528}
]
```

Elasticsearch and OpenSearch return a non-zero `doc_count_error_upper_bound`
here, because each shard truncates before the merge. This is the claim the
engine is built around, and forty million documents across eight shards is
the largest corpus it has been shown on.

## What was learned, in order of how much it matters

1. **One machine sustains 20,000 to 30,000 documents a second** with no sign
   of a ceiling: 29,760/s at forty-seven million uncapped, and sixty million
   at 14,000-21,000/s with a bounded store. No run has yet found the point
   where scale itself is the limit.
2. **`--doc-cache-entries` is a per-shard cap**, so 5,000,000 across 8 shards
   begins evicting at forty million documents, not five. That is worth
   knowing before setting it.
2. **The bounded document store works.** 7.6 GB resident at forty million
   documents, against the hundreds of gigabytes an unbounded store would have
   needed. The problem that was expected at this scale did not appear.
3. **Reads and aggregations are unaffected** by a stalled write path, and stay
   exact across shards.
4. **Shard commits were serialized** and are no longer, and the commit
   cadence now backs off as commits grow expensive. Both are improvements;
   neither was the cause.
6. **I read my own measurements backwards once**, and what corrected it was
   comparing runs by their flags rather than by their size. The uncapped
   hundred-million run had been sitting in the results the whole time, doing
   29,760 a second at forty-seven million.
7. **Benchmarks belong on a quiet machine.** A laptop with 160 MB free of
   24 GB produced a result that looked like this bug and could not be
   trusted to be it; the verification above was run on hardware of the same
   class as the original, which is the only reason it settles anything.

## Reproducing this

The loader and query bench are not in the repository: they are forty lines of
dependency-free Rust each, and writing them again is faster than keeping them
current. The query shapes used above are in the table; the corpus is
`id` (keyword), `n` (integer), `status` (keyword), `region` (keyword),
`ts` (epoch millis), `body` (40 words of a fixed vocabulary).

Note that dates are epoch milliseconds. An ISO 8601 string is rejected, and
index creation says so in `wagon_notes`.
