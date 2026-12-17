# Running Kaus at scale: what happened

One machine, one index, written to without pause. Azure `Standard_D32ds_v5`:
32 vCPU, 125 GB RAM, 1.2 TB NVMe. December 2026, against 1.5.0.

The short version: **one machine sustained 29,760 documents a second at
forty-seven million, and the run that appeared to collapse was a bug in a
flag, not a limit of scale.** That bug is fixed. The numbers below are kept
as they were measured, including the ones I first read wrongly.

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

Not scale. The run above set `--doc-cache-entries 5000000`; the 100-million
run on the same machine set no flags and was still doing **29,760 documents
a second at forty-seven million**, which is more documents than the stalled
run ever reached.

The bounded document store chose what to evict by reading every record's
last-touch in the shard, sorting them, and dropping the single record that
the current write had pushed over the cap --- a scan, an allocation and
about 1.3 million comparisons per write, under that shard's write lock. It
worsened over time because the scan only considers records older than the
commit floor: early on most were filtered out, and as the floor advanced
nearly all of them became candidates.

Reproducible in three minutes on a laptop, same corpus and load, one flag:

| | docs/s over time |
|---|---|
| no cap | 32,124 → 33,335 → 32,858 → 48,361 → 50,653 |
| `--doc-cache-entries 500000` | 38,686 → 14,583 → **4,222 → 4,234 → 4,193** |

Fixed: eviction runs in batches and selects rather than sorts.

The commit and merge counts above are real and two commits came out of
looking at them --- shards now commit concurrently, and the commit cadence
backs off as commits grow expensive. Neither was the cause. The arithmetic
is on [#47](https://github.com/Kaus-search/kausd/issues/47): the commit duty
cycle was 49%, and fixing it buys 1.6x against a 291x collapse.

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

1. **One machine sustains about 30,000 documents a second**, measured at
   forty-seven million documents with no sign of tailing off. The run that
   appeared to fall over had a bug in `--doc-cache-entries`, now fixed; the
   flag made every write past the cap scan its shard.
2. **The bounded document store works.** 7.6 GB resident at forty million
   documents, against the hundreds of gigabytes an unbounded store would have
   needed. The problem that was expected at this scale did not appear.
3. **Reads and aggregations are unaffected** by a stalled write path, and stay
   exact across shards.
4. **Shard commits were serialized** and are no longer, and the commit
   cadence now backs off as commits grow expensive. Both are improvements;
   neither was the cause.
5. **I read my own measurements backwards once**, and the thing that
   corrected it was comparing runs by their flags rather than by their size.
   The uncapped 100-million run had been sitting in the results the whole
   time, doing 29,760 a second at forty-seven million.

## Reproducing this

The loader and query bench are not in the repository: they are forty lines of
dependency-free Rust each, and writing them again is faster than keeping them
current. The query shapes used above are in the table; the corpus is
`id` (keyword), `n` (integer), `status` (keyword), `region` (keyword),
`ts` (epoch millis), `body` (40 words of a fixed vocabulary).

Note that dates are epoch milliseconds. An ISO 8601 string is rejected, and
index creation says so in `kaus_notes`.
