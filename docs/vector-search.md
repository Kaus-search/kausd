# Vector search: what is exact, what is approximate, and the numbers

Kaus answers `knn` two ways and the clause does not change. A segment with an
HNSW graph is searched approximately; a segment without one is scanned
exhaustively and every neighbour it returns is the true nearest. Which one
answered is in `explain`, and the recall the first costs against the second is
measured below.

This page is the one [ADR 0004](adr/0004-vector-search.md) asked for: *recall
published next to the latency*. An ANN index that is fast and quietly returns
the wrong neighbours is the failure that record exists to prevent, and it is
invisible without the exact answer to compare against.

- [The clause](#the-clause)
- [How the two paths are chosen](#how-the-two-paths-are-chosen)
- [Recall against the exhaustive path](#recall-against-the-exhaustive-path)
- [Where the graph starts paying for itself](#where-the-graph-starts-paying-for-itself)
- [What deletes cost](#what-deletes-cost)
- [What it costs to build and to keep](#what-it-costs-to-build-and-to-keep)
- [What is still not here](#what-is-still-not-here)

## The clause

```json
{"query": {"type": "knn", "field": "emb", "vector": [0.1, 0.2, ...], "k": 10}}
```

It is a query clause, not a block beside the query, so it composes:

```json
{"query": {"type": "script_score",
           "query": {"type": "knn", "field": "emb", "vector": [...], "k": 50},
           "expr": "score() * saturation(counter(\"likes\"), 50.0)"}}
```

That is the whole argument of ADR 0004: a similarity meets a counter that
changes without reindexing, in one compiled expression. Measured on three
documents, `mid` is less similar than `near` and five hundred times more
liked, and the expression puts it first.

Pair it with [two-phase ranking](ranking-phases.md) and the expensive part
moves off the match set: a cheap first phase cuts the field, and the vector
expression is paid for on `window` documents rather than on every one.

### The one knob

`num_candidates` on the Elasticsearch-compatible `knn`, which is the graph's
`ef`: how wide a candidate list the search carries. Higher is better recall
and more work. It defaults to 128 and is clamped to at least `k`, because a
list narrower than the answer cannot hold the answer.

It does nothing on a segment that is scanned. That is not an oversight: an
exact answer has no recall to trade, so there is nothing for the knob to buy
there. Before the graph existed the key was refused by name for exactly that
reason.

## How the two paths are chosen

A Tantivy segment is immutable — its documents, their ids and their columns
never change after the commit that wrote it — so a graph over one is valid for
as long as the segment is, and is built once. A later write lands in a
*different* segment; a merge produces a new segment with a new id and a new
graph, and the old files are swept.

A commit that seals a segment of at least **1,000 vectors** (`MIN_NODES_FOR_GRAPH`)
hands it to a thread of its own, which builds the graph and writes it to
`<index>/hnsw/<segment-id>.<field>.hnsw` — a magic number, a format version,
then a bincode payload, written under a temporary name and renamed into place.

**The commit does not wait for it.** A graph takes seconds to minutes and
`wait_for_commit` is on the request path, so read-your-writes must not wait
for a structure that only makes *later* queries faster. Until the build lands,
`knn` on the new segment scans.

That is the general rule, and it is what makes the whole thing safe to ship:

> **A missing or broken graph is a slower answer, never a wrong one and never
> an error.**

Every one of these falls through to the exhaustive scan, on that segment
alone, with the rest of the index unaffected:

| | |
|---|---|
| The segment has fewer than 1,000 vectors | Below that the scan is faster anyway — see [the crossover](#where-the-graph-starts-paying-for-itself) |
| The build has not finished yet | Or failed, or the disk was full |
| The file is truncated, corrupt, or not a graph | The magic number and the payload are both checked |
| The file is from a format version this build does not read | Checked before the payload is decoded, so a future layout is refused at the open rather than misread |
| The graph's dimensions or similarity disagree with the mapping | A mapping edited from 64 dimensions to 128 leaves a graph that measures a different distance |
| Deletes have made the over-fetch cost more than the scan | See [what deletes cost](#what-deletes-cost) |
| The query's whole neighbourhood has been deleted | The graph's candidate list comes back dead and the clause notices |

`explain` says which one ran:

```json
{"value": 0.8958, "description": "cosine similarity, HNSW graph at ef=128"}
{"value": 0.8958, "description": "cosine similarity, exhaustive"}
```

## Recall against the exhaustive path

Both paths through the compiled clause, against the same index, on the same
reader. k=10, 200 queries, cosine. Reproduce with:

```bash
cargo test -p kaus-query --release --test knn_measure \
    -- --ignored --nocapture --test-threads=1
```

`--test-threads=1` is not optional: these functions time a query, and two of
them at once inflate each other.

**Clustered vectors** — an intrinsic dimension far below the ambient one,
which is what a real embedding corpus looks like. 50,000 vectors:

| dims | ef | recall@10 | graph | scan | |
|---:|---:|---:|---:|---:|---:|
| 64 | 32 | 0.763 | 91 µs | 5,930 µs | 65x |
| 64 | 64 | 0.894 | 150 µs | 5,930 µs | 39x |
| 64 | **128** | **0.969** | **252 µs** | 5,930 µs | **24x** |
| 64 | 256 | 0.996 | 423 µs | 5,930 µs | 14x |
| 64 | 1024 | 1.000 | 1,513 µs | 5,930 µs | 4x |
| 256 | 32 | 0.633 | 994 µs | 22,688 µs | 23x |
| 256 | 64 | 0.805 | 1,619 µs | 22,688 µs | 14x |
| 256 | **128** | **0.935** | **2,783 µs** | 22,688 µs | **8x** |
| 256 | 256 | 0.992 | 4,736 µs | 22,688 µs | 5x |
| 256 | 1024 | 1.000 | 9,862 µs | 22,688 µs | 2x |

**Uniform random vectors**, which is close to the worst case for any graph
index and is published because leaving it out would make the table a sales
document:

| dims | ef | recall@10 | graph | scan | |
|---:|---:|---:|---:|---:|---:|
| 64 | 32 | 0.635 | 121 µs | 5,913 µs | 49x |
| 64 | 64 | 0.804 | 203 µs | 5,913 µs | 29x |
| 64 | 128 | 0.931 | 335 µs | 5,913 µs | 18x |
| 64 | 256 | 0.993 | 637 µs | 5,913 µs | 9x |
| 64 | 1024 | 1.000 | 2,098 µs | 5,913 µs | 3x |
| 256 | 32 | 0.459 | 1,124 µs | 22,749 µs | 20x |
| 256 | 64 | 0.647 | 1,847 µs | 22,749 µs | 12x |
| 256 | 128 | 0.858 | 2,996 µs | 22,749 µs | 8x |
| 256 | 256 | 0.974 | 4,996 µs | 22,749 µs | 5x |
| 256 | 1024 | 1.000 | 10,019 µs | 22,749 µs | 2x |

**Read the 256-dimension rows honestly.** What makes them hard is that there
is barely a gradient to navigate. The harness prints the similarity profile
of one query against each corpus, and it is the explanation for the whole
recall column:

| corpus | nearest | 10th | 1000th | median |
|---|---:|---:|---:|---:|
| clustered, 64 dims | 0.757 | 0.732 | 0.634 | 0.497 |
| clustered, 256 dims | 0.614 | 0.606 | 0.562 | 0.499 |
| uniform, 256 dims | 0.635 | 0.614 | 0.564 | 0.500 |

At 256 dimensions the 1000th neighbour is within 0.05 of the nearest. No
index can invent a gradient that is not in the data, and a graph is a
gradient-following algorithm.

**`ef=1024` reaches recall 1.000 on every corpus here**, which is the
evidence that the graph is correct rather than lossy: it finds the right
answers, it just needs a wide enough search to do it. A graph with edges
missing would plateau below 1.000 however wide the search got.

That row is also the honest answer to "should I turn the knob up". Each
doubling of `ef` roughly doubles the work, and by 1024 the graph is two to
four times faster than the scan rather than twenty. Keep going and you buy
the exhaustive search back at a higher price — at which point the thing to
do is stop, because the scan is already exact and already there.

**And the comparison that is not flattering:** hnswlib reaches about 0.95
recall@10 at `ef=64` where this needs roughly `ef=128`. The graph is correct
and its quality has room to improve.

### The graph on its own

`cargo test -p kaus-query --release --test hnsw_recall -- --ignored --nocapture`
measures the data structure without a segment, a fast field or a collector in
the way. Those figures are close to the ones above, which is the useful thing
to know about them: **the query path is not where the recall goes**.

## Where the graph starts paying for itself

`MIN_NODES_FOR_GRAPH` is 1,000, and until this was measured that figure was a
guess. Clustered vectors, ef=128:

| vectors | 64 dims | | 256 dims | |
|---:|---:|---:|---:|---:|
| | speedup | recall@10 | speedup | recall@10 |
| 1,000 | 1.5x | 1.000 | 2.7x | 1.000 |
| 2,000 | 2.8x | 1.000 | 4.0x | 0.994 |
| 5,000 | 6.3x | 0.995 | 7.1x | 0.950 |
| 10,000 | 10.9x | 0.994 | 9.4x | 0.912 |
| 20,000 | 21.5x | 0.973 | 8.4x | 0.930 |
| 50,000 | 24.1x | 0.969 | 8.1x | 0.935 |

The floor holds: at 1,000 vectors the graph is already faster and still exact,
so it is a conservative place to start rather than one that costs anything.
The guess was right, which is worth saying out loud, because it was a guess.

## What deletes cost

A graph is built once and never updated, so deletes accumulate against it. The
query path filters them out of the result, which means asking the graph for
more than `k` so that `k` survive.

How many more is the whole question. The first version asked for `k + deleted`,
on the reasoning that every deleted document might be in the answer. It is
correct and it is ruinous: a graph that had lost 5% of its documents went from
279 µs to 1,773 µs a query, because every search became a thousand wide.

Deleted documents are not concentrated in anyone's top `k`. So the fetch is
the expected number plus three standard deviations of the binomial that
governs how many come back dead — and when that is not enough, the clause
notices it came up short and scans. 20,000 vectors of 64 dimensions:

| deleted | recall@10 | graph | scan |
|---:|---:|---:|---:|
| 0 | 0.980 | 127 µs | 2,559 µs |
| 1,000 | 0.978 | 124 µs | 2,373 µs |
| 5,000 | 0.974 | 126 µs | 1,874 µs |
| 10,000 | 0.956 | 120 µs | 1,234 µs |
| 12,000 | 0.946 | 122 µs | 981 µs |

Latency is flat, which is the fix working. Recall drifts down, which is the
graph itself degrading: its edges point at documents that are no longer there,
so the walk has fewer live routes to take. **A segment with heavy deletes is a
segment whose graph should be rebuilt**, and a merge is what does that.

## What it costs to build and to keep

| | 64 dims | 256 dims |
|---|---:|---:|
| Build, 50,000 clustered vectors | 13 s | 74 s |
| Build, 50,000 uniform vectors | 21 s | 90 s |
| Build rate | 2,300–3,900 /sec | 560–670 /sec |
| Graph file | 20.2 MB | 56.8 MB |
| Per vector | 424 B | 1,191 B |
| Of that, edges | 168 B | 167 B |

**The edges cost about 167 bytes a node whatever the dimension** — 63% on top
of a 64-dimension vector and 5.4% on top of a 768-dimension one. At the sizes
real embeddings use the graph's structure is noise and the vectors are the
whole file.

What is not noise is that **the graph holds its own copy of the vectors**, so
a field with a graph costs its fast field plus the same vectors again, and the
graph is on the heap once loaded rather than mapped. [sizing.md](sizing.md)
has what that means for a machine.

**The build is single-threaded**, at a few thousand vectors a second against
hnswlib's 20,000–50,000, and it slows with the dimension because every edge
costs a full dot product. That is not a constant factor to shave: hnswlib
builds on many
threads and this builds on one. It is the reason the build is off the commit
path rather than on it, and the reason a freshly sealed million-vector segment
scans for several minutes before its graph lands.

A graph is snapshotted with its segment and hard-linked rather than copied,
for the same reason segment files are: both are written once and never
touched again.

## What is still not here

**Quantisation.** A `dense_vector` is `f32`. A 768-dimension vector is 3 KB a
document and 3 GB at a million documents, before the graph holds its own copy.
`i8` is four times smaller and is what makes that affordable.
[Issue #43](https://github.com/Kaus-search/kausd/issues/43) tracks it.

**Rebuilding a graph a segment has outgrown.** Deletes degrade recall and
nothing rebuilds a graph in place; only a merge does, by producing a new
segment.

**Tuning `M` and `ef_construction`.** They are constants (16 and 200). The
query-time `ef` is the only knob exposed, which is the right first set of
controls and not the complete one.
