# Vector search: what is exact, what is approximate, and the numbers

Wagon answers `knn` two ways and the clause does not change. A segment with an
HNSW graph is searched approximately; a segment without one is scanned
exhaustively and every neighbour it returns is the true nearest. Which one
answered is in `explain`, and the recall the first costs against the second is
measured below.

The graph stores its vectors as `i8`. The fast field does not, which is what
makes the sentence above still true: the scan is exact, it is the oracle every
recall figure here is measured against, and it is what the graph's own
candidates are rescored with before they are returned.

This page is the one [ADR 0004](adr/0004-vector-search.md) asked for: *recall
published next to the latency*. An ANN index that is fast and quietly returns
the wrong neighbours is the failure that record exists to prevent, and it is
invisible without the exact answer to compare against.

- [The clause](#the-clause)
- [How the two paths are chosen](#how-the-two-paths-are-chosen)
- [Recall against the exhaustive path](#recall-against-the-exhaustive-path)
- [Quantisation: the graph holds `i8`](#quantisation-the-graph-holds-i8)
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
cargo test -p wagon-query --release --test knn_measure \
    -- --ignored --nocapture --test-threads=1
```

`--test-threads=1` is not optional: these functions time a query, and two of
them at once inflate each other.

**Clustered vectors** — 50,000 of them, with the cluster noise held at a
constant per-dimension amplitude:

| dims | ef | recall@10 | graph | scan | |
|---:|---:|---:|---:|---:|---:|
| 64 | 32 | 0.767 | 96 µs | 5,912 µs | 62x |
| 64 | 64 | 0.892 | 144 µs | 5,912 µs | 41x |
| 64 | **128** | **0.967** | **232 µs** | 5,912 µs | **26x** |
| 64 | 256 | 0.995 | 425 µs | 5,912 µs | 14x |
| 64 | 1024 | 1.000 | 1,471 µs | 5,912 µs | 4x |
| 256 | 32 | 0.641 | 963 µs | 22,941 µs | 24x |
| 256 | 64 | 0.805 | 1,499 µs | 22,941 µs | 15x |
| 256 | **128** | **0.934** | **2,497 µs** | 22,941 µs | **9x** |
| 256 | 256 | 0.992 | 4,183 µs | 22,941 µs | 6x |
| 256 | 1024 | 1.000 | 8,978 µs | 22,941 µs | 3x |
| 768 | 32 | 0.447 | 5,407 µs | 67,616 µs | 13x |
| 768 | 64 | 0.593 | 7,650 µs | 67,616 µs | 9x |
| 768 | **128** | **0.737** | **11,052 µs** | 67,616 µs | **6x** |
| 768 | 256 | 0.850 | 14,676 µs | 67,616 µs | 5x |
| 768 | 1024 | 0.982 | 22,670 µs | 67,616 µs | 3x |

**Uniform random vectors**, which is close to the worst case for any graph
index and is published because leaving it out would make the table a sales
document:

| dims | ef | recall@10 | graph | scan | |
|---:|---:|---:|---:|---:|---:|
| 64 | 32 | 0.624 | 129 µs | 5,911 µs | 46x |
| 64 | 64 | 0.799 | 216 µs | 5,911 µs | 27x |
| 64 | 128 | 0.929 | 344 µs | 5,911 µs | 17x |
| 64 | 256 | 0.993 | 645 µs | 5,911 µs | 9x |
| 64 | 1024 | 1.000 | 2,059 µs | 5,911 µs | 3x |
| 256 | 32 | 0.456 | 1,016 µs | 22,764 µs | 22x |
| 256 | 64 | 0.653 | 1,630 µs | 22,764 µs | 14x |
| 256 | 128 | 0.858 | 2,606 µs | 22,764 µs | 9x |
| 256 | 256 | 0.974 | 4,382 µs | 22,764 µs | 5x |
| 256 | 1024 | 1.000 | 9,061 µs | 22,764 µs | 3x |
| 768 | 32 | 0.380 | 5,219 µs | 67,862 µs | 13x |
| 768 | 64 | 0.526 | 7,539 µs | 67,862 µs | 9x |
| 768 | 128 | 0.677 | 11,032 µs | 67,862 µs | 6x |
| 768 | 256 | 0.796 | 14,708 µs | 67,862 µs | 5x |
| 768 | 1024 | 0.971 | 22,893 µs | 67,862 µs | 3x |

**The 768-dimension rows here are not a realistic corpus and are published
anyway.** The generator adds the same per-dimension noise whatever the
dimension, so the noise *vector* grows as `sqrt(dims)` against a unit
centre: at 64 dimensions it is 0.58 of the centre, at 256 it is 1.15, and at
768 it is 2.0. By 768 the "clustered" corpus has no clusters left in it and
is indistinguishable from the uniform one, which is exactly what the two
tables show. A corpus with no gradient is not a hard problem for a graph
index, it is an impossible one, and reading those rows as "Wagon recalls 0.74
at 768 dimensions" would be reading them wrong.

The fix is a corpus whose geometry does not change with the dimension —
`tight` in the harness, identical to `clustered` at 64 and holding the same
cluster tightness at 768. That is the realistic shape, and it is the corpus
the [quantisation table](#quantisation-the-graph-holds-i8) uses:

| corpus | dims | ef | recall@10 | graph | scan | |
|---|---:|---:|---:|---:|---:|---:|
| tight | 768 | 128 | 0.945 | 8,650 µs | 68,699 µs | 8x |

**Read the thin-gradient rows honestly.** What makes them hard is that there
is barely a gradient to navigate. The harness prints the similarity profile
of one query against each corpus, and it is the explanation for the whole
recall column:

| corpus | nearest | 10th | 1000th | median |
|---|---:|---:|---:|---:|
| clustered, 64 dims | 0.757 | 0.732 | 0.634 | 0.497 |
| clustered, 256 dims | 0.614 | 0.606 | 0.562 | 0.499 |
| uniform, 256 dims | 0.635 | 0.614 | 0.564 | 0.500 |
| clustered, 768 dims | 0.571 | 0.560 | 0.536 | 0.500 |
| uniform, 768 dims | 0.574 | 0.565 | 0.537 | 0.500 |

At 256 dimensions the 1000th neighbour is within 0.05 of the nearest, and at
768 within 0.035. No index can invent a gradient that is not in the data,
and a graph is a gradient-following algorithm.

**`ef=1024` reaches recall 1.000 at 64 and 256 dimensions and 0.97–0.98 at
768**, which is the evidence that the graph is correct rather than lossy: it
finds the right answers, it just needs a wide enough search to do it. A
graph with edges missing would plateau far below that however wide the
search got. The 768 rows do not quite reach 1.000 because `ef=1024` is still
only 2% of a 50,000-vector graph and those two corpora have no gradient to
follow.

That row is also the honest answer to "should I turn the knob up". Each
doubling of `ef` roughly doubles the work, and by 1024 the graph is two to
four times faster than the scan rather than twenty. Keep going and you buy
the exhaustive search back at a higher price — at which point the thing to
do is stop, because the scan is already exact and already there.

**And the comparison that is not flattering:** hnswlib reaches about 0.95
recall@10 at `ef=64` where this needs roughly `ef=128`. The graph is correct
and its quality has room to improve. Quantisation did not change that either
way — see [the cost table](#what-it-cost-against-the-same-measurement-before-quantisation).

### The graph on its own

`cargo test -p wagon-query --release --test hnsw_recall -- --ignored --nocapture`
measures the data structure without a segment, a fast field or a collector in
the way. Those figures are close to the ones above, which is the useful thing
to know about them: **the query path is not where the recall goes**.

## Quantisation: the graph holds `i8`

[Issue #43](https://github.com/wagondb/wagondb/issues/43) argued this from
memory: a 768-dimension `f32` vector is 3 KB a document and 3 GB at a million
documents, and the graph holds its own copy on top. The graph now stores one
`i8` a dimension and one `f32` scale a vector instead.

### The scheme, and what was rejected

**Per-vector, symmetric, max-absolute.** `scale = max|x| / 127` and
`code = round(x / scale)`, reconstructing as `code * scale`. One extra float
a vector, which is 0.5% of what it saves at 768 dimensions.

| rejected | why |
|---|---|
| Per-dimension min/max (FAISS `SQ8`) | The better fit when dimensions have wildly different ranges, which raw feature vectors do and the output of an embedding model does not — every dimension comes out of the same trained projection. Its asymmetric offset also breaks the arithmetic: reconstructing `s_j q_j + o_j` means a dot product no longer factorises into an integer sum times a scalar, so every comparison pays a per-dimension float multiply. |
| One global scale for the segment | The same number of bytes as a per-vector scale and strictly worse: one short vector among long ones is crushed into a handful of levels. Embedding corpora are not length-normalised in general — the mapping offers cosine precisely because callers do not normalise. |
| Asymmetric / zero-point | Embedding dimensions sit roughly on zero, so the extra level a zero-point buys is worth less than the integer arithmetic it costs. |
| Quantising the fast field too | This is the one that would have made the headline number four times better, and it is the one that cannot be done. The `f32` column **is** the brute-force oracle [ADR 0004](adr/0004-vector-search.md) requires. Quantise it and the comparison that proves the index works stops existing — and so does the exact answer the graph's candidates are rescored against. |

**Why this scheme is exactly right for cosine.** Cosine is scale-invariant,
and so is the quantiser's only free parameter: `cos(x̂, ŷ)` works out to
`(q_x · q_y) / (|q_x| |q_y|)` and the scales cancel completely. For a cosine
field the stored scale therefore cannot bias a similarity at all, and the
whole error is the direction error from rounding — bounded at half a step a
dimension. A test asserts the cancellation by scaling a corpus by 1,000 and
checking the distances do not move by one bit.

**L2 and dot product are not scale-invariant** and do see the magnitude
error, bounded by `sqrt(dims) * scale / 2`. They are supported rather than
refused, and L2's recall against full-precision brute force is asserted in
the suite rather than assumed. L2 also does *not* use the integer dot
product: the expanded `|x|² - 2x·y + |y|²` cancels catastrophically for two
near vectors, and measured, a node's distance to itself came out as 4.9e-4
instead of 0 — larger than the gap between its first and tenth neighbour.
It differences per dimension instead, which costs an L2 build some speed and
is the right way round.

### Recall of the quantised graph against the `f32` exhaustive oracle

Not against the `f32` graph: a loss the two of them shared would be
invisible that way. 50,000 vectors, k=10, 200 queries, ef=128.

| corpus | dims | quantised, no rescore | rescored 1x | **3x (shipping)** | 10x |
|---|---:|---:|---:|---:|---:|
| clustered | 64 | 0.955 | 0.967 | **0.967** | 0.967 |
| clustered | 768 | 0.736 | 0.736 | **0.736** | 0.736 |
| tight | 768 | 0.940 | 0.945 | **0.945** | 0.945 |

and what each pass costs:

| corpus | dims | no rescore | 1x | 3x | 10x | scan |
|---|---:|---:|---:|---:|---:|---:|
| clustered | 64 | 233 µs | 231 µs | 237 µs | 268 µs | 5,912 µs |
| clustered | 768 | 10,645 µs | 10,752 µs | 11,090 µs | 12,126 µs | 67,912 µs |
| tight | 768 | 8,167 µs | 8,326 µs | 8,650 µs | 9,692 µs | 68,699 µs |

### What it cost, against the same measurement before quantisation

| corpus | dims | recall@10 `f32` | recall@10 `i8` | cost |
|---|---:|---:|---:|---:|
| clustered | 64 | 0.969 | 0.967 | 0.002 |
| uniform | 64 | 0.931 | 0.929 | 0.002 |
| clustered | 256 | 0.935 | 0.934 | 0.001 |
| uniform | 256 | 0.858 | 0.858 | 0.000 |
| clustered | 768 | 0.747 | 0.737 | 0.010 |
| uniform | 768 | 0.682 | 0.677 | 0.005 |
| tight | 768 | 0.958 | 0.945 | 0.013 |

**0.000 to 0.013 recall@10**, worst on the one corpus at 768 dimensions that
has real structure in it. Against:

| | 64 dims | 256 dims | 768 dims |
|---|---:|---:|---:|
| Graph file, `f32` | 424 B/vector | 1,191 B/vector | 3,190 B/vector |
| Graph file, `i8` | **236 B** | **427 B** | **923 B** |
| | 1.8x smaller | 2.8x smaller | 3.5x smaller |
| Build, 50,000 clustered, `f32` | 12.9 s | 88.7 s | 324.9 s |
| Build, 50,000 clustered, `i8` | **8.1 s** | **11.7 s** | **17.5 s** |
| | 1.6x faster | 7.6x faster | 18.6x faster |
| Query at ef=128, `f32` | 231 µs | 2,861 µs | 10,915 µs |
| Query at ef=128, `i8` | 232 µs | 2,497 µs | 11,052 µs |

**The build speed-up was not the point and is the largest effect here.** A
768-dimension segment of 50,000 vectors took five and a half minutes to
build a graph for and now takes seventeen seconds. Most of a build is
distances between nodes, every one of those is now an exact `i32` dot
product over a quarter as many bytes, and the cost that dominated is gone.
The "a freshly sealed million-vector segment scans for several minutes
before its graph lands" problem is an order of magnitude smaller than it
was.

**The query is not faster**, which is worth saying because the memory is a
quarter. The query vector is deliberately *not* quantised — see below — so
the inner loop converts each code to a float and multiplies, and that is
about what an `f32` multiply cost. The win at 256 dimensions is cache, and
at 768 it is gone again.

### Why rescoring, and why three

The graph's own distances are quantised, so its order is an order in a
slightly distorted space. The fast field still holds every vector exactly,
so the clause over-fetches `3k` candidates from the graph and re-ranks them
against those — a few microseconds of fast-field reads against a scan that
reads every vector in the segment.

That buys two separate things:

- **The score is exact on every path.** `score()` is what a `script_score`
  multiplies a live counter by, and a segment returns its own top `k` which
  the collector then merges with other segments' **by score**. A quantised
  score is not a cosmetic imprecision there; it is the number a
  cross-segment merge is decided on. This is why rescoring at `1x` — which
  reorders nothing within a segment — still recovered 0.012 recall@10 at 64
  dimensions: that corpus is two segments.
- **Misranked candidates at the boundary of the top `k`.** Worth 0.000 to
  0.001 at 50,000 vectors and ef=128, and worth a whole neighbour on a
  1,200-node graph where ef=128 reaches a tenth of the graph. The second is
  why the multiplier is 3 and not 1; `10x` costs 12% of the query and was
  worth nothing on any corpus tried, which is where it stops.

**Over-fetching never changes whether the graph is used.** The clause
abandons the graph when the fetch would walk more than half of it, and that
line is decided before the multiplier is applied — otherwise turning
rescoring on would have moved it by a factor of three, and nothing in the
answer would say why.

`explain` says which happened:

```json
{"description": "cosine similarity, HNSW graph at ef=128, top 3x rescored against the full-precision vectors"}
```

### Is it on by default? Yes, always, with no knob

There is no per-field setting and no dimension threshold, and the reasons
are the measurements above:

- The recall cost is **0.000 to 0.013**, and a caller who wants it back has
  a better lever than `f32`: on the clustered 768 corpus the *quantised*
  graph at `ef=256` recalls 0.850 where the `f32` graph at `ef=128`
  recalled 0.747 — more recall, a third of the memory, 1.3x the latency.
  An `f32` option would be a knob whose only effect is to make the resident
  graph up to 3.5x bigger for recall that is cheaper to buy elsewhere.
- It is smaller **and** faster to build at every dimension measured,
  including 64, where quantisation has the least to win because the edges
  are already most of the file.
- A per-field setting would double the number of graph layouts to test and
  to keep a format version for. Two layouts in the suite means one of them
  is the one nobody runs.

A caller who disagrees can turn the *rescoring* down or off per query
context; that is the knob that exists, and it is there because the
measurement above needed both halves.

## Where the graph starts paying for itself

`MIN_NODES_FOR_GRAPH` is 1,000, and until this was measured that figure was a
guess. Clustered vectors, ef=128:

| vectors | 64 dims | | 256 dims | |
|---:|---:|---:|---:|---:|
| | speedup | recall@10 | speedup | recall@10 |
| 1,000 | 1.3x | 1.000 | 2.4x | 1.000 |
| 2,000 | 2.3x | 1.000 | 3.5x | 0.994 |
| 5,000 | 5.8x | 0.996 | 6.3x | 0.950 |
| 10,000 | 10.4x | 0.992 | 7.3x | 0.909 |
| 20,000 | 19.5x | 0.973 | 8.0x | 0.925 |
| 50,000 | 24.3x | 0.967 | 9.1x | 0.934 |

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
| 0 | 0.980 | 118 µs | 2,382 µs |
| 1,000 | 0.978 | 122 µs | 2,251 µs |
| 5,000 | 0.978 | 120 µs | 1,786 µs |
| 10,000 | 0.960 | 120 µs | 1,193 µs |
| 12,000 | 0.948 | 115 µs | 964 µs |

Latency is flat, which is the fix working. Recall drifts down, which is the
graph itself degrading: its edges point at documents that are no longer there,
so the walk has fewer live routes to take. **A segment with heavy deletes is a
segment whose graph should be rebuilt**, and a merge is what does that.

## What it costs to build and to keep

| | 64 dims | 256 dims | 768 dims |
|---|---:|---:|---:|
| Build, 50,000 clustered vectors | 8.1 s | 11.7 s | 17.5 s |
| Build, 50,000 uniform vectors | 12.7 s | 12.7 s | 18.1 s |
| Build rate | 3,900–6,200 /sec | 3,900–4,300 /sec | 2,800–2,900 /sec |
| Graph file | 11.3 MB | 20.4 MB | 44.0 MB |
| Per vector | 236 B | 427 B | 923 B |
| The same `f32` vectors in the index | 256 B | 1,024 B | 3,072 B |

**The graph is now smaller than the column it indexes** at every dimension
above 64, which it was not before: the same table read 424 B, 1,191 B and
3,190 B a vector when the graph held `f32`. What is left on top of the one
byte a dimension is the edges, at roughly 150–170 bytes a node whatever the
dimension — 68% on top of a 64-dimension code and 18% on top of a
768-dimension one. (It drifts a little with segment size: a smaller graph
has slightly fewer neighbours a node.)

**The graph still holds its own copy of the vectors**, so a field with a
graph costs its `f32` fast field plus an `i8` copy, and the graph is on the
heap once loaded rather than mapped. [sizing.md](sizing.md) has what that
means for a machine — and the part that is resident heap is the part
quantisation shrank.

**The build is still single-threaded**, and it is now 1.6x to 18.6x faster
than it was, because most of a build is distances between nodes and every
one of those is an exact `i32` dot product over a quarter as many bytes. At
768 dimensions a 50,000-vector segment went from five and a half minutes to
seventeen seconds. hnswlib still builds on many threads where this builds on
one, so the comparison is unchanged in kind; the gap is much smaller. The
build stays off the commit path for the same reason as before.

A graph is snapshotted with its segment and hard-linked rather than copied,
for the same reason segment files are: both are written once and never
touched again.

## What is still not here

**Quantisation of the stored column.** The graph holds `i8`; the fast field
holds `f32`, so a 768-dimension vector is still 3 KB a document and 3 GB at
a million. That is deliberate and not an oversight — the `f32` column is the
brute-force oracle every number on this page is measured against, and the
exact answer the graph's candidates are rescored with. Quantising it is a
separate decision with a real cost on the other side of it, and it has not
been made.

**Rebuilding a graph a segment has outgrown.** Deletes degrade recall and
nothing rebuilds a graph in place; only a merge does, by producing a new
segment.

**Tuning `M` and `ef_construction`.** They are constants (16 and 200). The
query-time `ef` is the only knob exposed, which is the right first set of
controls and not the complete one.
