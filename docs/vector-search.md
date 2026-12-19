# Vector search: what is exact, what is approximate, and the numbers

Kaus has two things for vectors. One ships and answers every query exactly.
The other is built, tested, measured and can now be saved and loaded, but is
**not wired into the query path yet** — the measurements below say why.

## What ships: exhaustive kNN

`knn` scores every document in the index that carries the field. Every
neighbour it returns is the true nearest, and the cost is linear.

```json
{"query": {"type": "knn", "field": "emb", "vector": [0.1, 0.2, ...], "k": 10}}
```

It is a query clause, not a block beside the query, so it composes:

```json
{"query": {"type": "script_score",
           "query": {"type": "knn", "field": "emb", "vector": [...], "k": 50},
           "expr": "score() * saturation(counter(\"likes\"), 50.0)"}}
```

That is the whole argument of [ADR 0004](adr/0004-vector-search.md): a
similarity meets a counter that changes without reindexing, in one compiled
expression. Measured on three documents, `mid` is less similar than `near` and
five hundred times more liked, and the expression puts it first.

**When it stops being the right answer:** a scan of 50,000 vectors of 64
dimensions takes about 1.9 ms, and 256 dimensions about 6.9 ms. Multiply by
your query rate. At thousands of vectors this is free; at millions it is not.

Pair it with [two-phase ranking](ranking-phases.md) and the expensive part moves off the match set: a cheap first phase cuts the field, and the vector expression is paid for on `window` documents rather than on every one.

## What is built but not switched on: the HNSW graph

`crates/kaus-query/src/hnsw.rs`. Written here rather than taken from a crate
because ADR 0004 set three conditions and the obvious crates fail them:
`hnsw_rs` documents insertion-race deviation and has no seed API, `usearch`
needs a C++ toolchain in `cargo install`.

It meets the conditions:

- **Reproducible.** A node's level comes from hashing its document id, not
  from an RNG, so the graph does not depend on insertion order, thread count
  or a seed somebody forgot to set. There is a test that builds the same
  points forwards and backwards and compares every edge.
- **Measured against brute force**, below, including the case that makes it
  look worst.
- **No new toolchain.** It is Rust with no dependencies outside the workspace.

### Recall against an exhaustive search

Reproduce with:

```bash
cargo test -p kaus-query --release --test hnsw_recall -- --ignored --nocapture
```

Uniform random vectors, 200 queries, recall@10:

| vectors | dims | ef=32 | ef=64 | ef=128 | scan | graph (ef=128) |
|---:|---:|---:|---:|---:|---:|---:|
| 10,000 | 64 | 0.745 | 0.901 | **0.983** | 368 µs | 152 µs |
| 50,000 | 64 | 0.511 | 0.703 | **0.872** | 1,916 µs | 210 µs |
| 50,000 | 256 | 0.135 | 0.229 | **0.376** | 6,917 µs | 880 µs |

Clustered vectors — which is what a real embedding corpus looks like, an
intrinsic dimension far below the ambient one — 20,000 × 64:

| ef=16 | ef=32 | ef=64 | ef=128 |
|---:|---:|---:|---:|
| 0.696 | 0.794 | 0.908 | **0.980** |

**Read the 256-dimension row honestly.** Uniform random vectors in high
dimensions are close to the worst case for any graph index: the 10th nearest
neighbour sits at similarity 0.700 and the 1000th at 0.603, so there is barely
anything to navigate towards. It is published because leaving it out would
make the table a sales document. Recall does reach 1.000 at `ef=1024`, which
is the evidence that the graph is correct rather than lossy — it finds the
right answers, it just needs a wide search to do it.

**And the comparison that is not flattering:** hnswlib reaches about 0.95
recall@10 at `ef=64` where this needs roughly `ef=128`. The graph is correct
and its quality has room to improve.

### Why it is not switched on

It builds at about **2,100 vectors per second** (5,000 vectors in 2.0 s;
50,000 in 26 s). hnswlib builds at 20,000–50,000 per second.

That is 1.6x faster than it was, from precomputing vector norms instead of
recomputing them inside the distance function. Cosine needs the length of
both operands, and `Similarity::score` recomputed both on every call --
three passes over the vectors where one will do, repeated for every
comparison in a build that makes hundreds per node. The lengths are now
computed once per vector, and the query's once per search rather than once
per node visited.

Every recall figure in the tables above is unchanged, which is the point:
the arithmetic is bit-identical, not approximately equal. A test asserts
that against `Similarity::score` for every pair in a graph, comparing
`to_bits()` rather than a tolerance -- a one-bit difference can reorder two
nearly tied candidates, which changes an edge, which changes the graph, and
reproducibility is what this index was written from scratch to get. The
norms are derived rather than stored, so the on-disk format did not change;
`load` recomputes them in one pass.

It does not close the gap. hnswlib is still an order of magnitude faster,
and the remaining difference is not a constant factor to shave: it builds
on many threads, and this builds on one.

A graph built lazily on the first query that needs it would mean a first query
that takes eleven minutes on a million vectors. So turning this on needs the
graph built when the segment is written and persisted beside it.

**Half of that now exists.** Since 1.6.0 a graph can be written and read back:
`Hnsw::save` and `Hnsw::load`, with a magic number and a format version ahead
of the payload, and a test that a loaded graph returns the same neighbours in
the same order with bit-identical distances. What is still missing is the
other half — building it when a segment is sealed, and routing `knn` through
it with the scan as the fallback for segments that have none. Until that
exists, exhaustive search is both correct and the faster thing to ship.

One measurement from adding it, because it changes where compression is worth
spending effort: the edges cost about 160 bytes a node whatever the dimension.
That is 63% on top of 64-dimension vectors and **5.2% on top of 768-dimension
ones**. At the sizes real embeddings use, the graph is noise and the vectors
are the whole file.

[Issue #43](https://github.com/Kaus-search/kausd/issues/43) tracks it.

### Not designed in yet

Quantisation. A 768-dimension `f32` vector is 3 KB a document and 3 GB at a
million documents before the graph exists. `i8` is four times smaller and is
what makes the memory affordable. `docs/sizing.md` needs re-measuring rather
than extrapolating once vectors are in it.
