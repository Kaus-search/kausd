# 4. Vector search, and the one question that is not "which HNSW"

**Status:** proposed · **Date:** 2026-12-16

## Context

[Issue #34][34] says Kaus has no vector search, "which in 2026 is the first
question most people ask", and asks for a design before much code. It names
four questions. Three have ordinary answers and one decides whether this is
part of the engine or bolted onto the side of it.

## The question that matters

Kaus exists to rank by things that change: counters updated in place, and a
compiled expression that reads them. A vector score that cannot appear *in
that expression* would make vector search a separate ranking path -- a
`knn` block whose result is either the answer or is combined with the real
ranking by a fixed formula somebody picked. That is what "bolted on" means
here, and it is worth more than the index choice.

The engine already has the shape for the answer.
`EvalContext` (`crates/kaus-collect/src/eval.rs`) hands an expression four
things: `field(name)`, `counter(name)`, `param(name)` and `score()`. A
`script_score` wraps an inner query and sees that query's score through
`score()`.

So if a `knn` clause is **a query**, its similarity is already reachable:

```json
{"script_score": {
   "query": {"knn": {"field": "embedding", "vector": [...], "k": 200}},
   "expr": "score() * saturation(likes, 100) * recency(created_at)"}}
```

`score()` is the cosine similarity; `likes` is a live counter; the whole thing
is one compiled expression over one candidate set. Nothing new is needed in
the expression language, and a vector search is ranked by the same machinery
as every other search.

That is the design. The rest follows from it.

## Decisions

**1. `knn` is a `Query` variant, not a sibling of `query`.**

Elasticsearch has both: a top-level `knn` and a `knn` query clause. Kaus
implements the clause. A top-level block that bypasses the query tree cannot
be put inside a `bool`, which is exactly where a filtered vector search needs
to be, and cannot be wrapped by `script_score`, which is the point above.

It composes: `bool.filter` narrows, `knn` scores, `script_score` combines.

**2. Vectors live in their own store, beside the index -- as counters do.**

A `dense_vector` field is not a Tantivy field. It goes in a store keyed by
document id, like `kaus-counters` and `kaus-docstore`, for one decisive
reason: **a counter update must not touch the vector.** If the vector lived
in the Tantivy document, a like would mean reindexing the document, which is
the cost this engine exists to avoid. Issue #34 asks what happens to vectors
on an in-place counter update; the answer has to be "nothing", and that
requires separation.

The HNSW graph is built over that store and persists beside it.

**3. Sharding: a routed kNN searches one shard; an unrouted one fans out.**

This is the existing shape. A routed query already searches one shard and
says so. For kNN the fan-out needs each shard to return its own top `k` and
the coordinator to merge -- which is correct for similarity, because unlike
BM25 a cosine distance does not depend on corpus statistics. **kNN therefore
needs no `dfs` round trip**, and the global top-k is exactly the merge of the
per-shard top-ks. That is a genuine simplification over text scoring and
should be stated in the docs rather than left for someone to worry about.

**4. The index: a dependency, with the bar stated.**

Tantivy has no HNSW. The candidates, as of December 2026:

| | |
|---|---|
| [`hnsw_rs`][h] | 0.3.4, Feb 2026. Multithreaded insert and search, dump/reload. Distances live in a separate crate (`anndists`). No seed API, and it documents insertion-race deviation, so builds are not reproducible. |
| [`instant-distance`][i] | Pure Rust, v0.6.1, but the registry metadata is years old and maintenance is unclear. |
| [`usearch`][u] | 2.25.2. SIMD, `bf16`/`i8`, can view an index from disk without loading it. C++11 core, so it is a build-hygiene question for a crate that ships `cargo install`-able binaries. |

**No decision is made here**, deliberately: the three were compared on
documentation rather than on this corpus, and one third-party evaluation
([arrowspace-rs#149][a]) rejected all three for its own reasons. What this
record fixes is the **bar**: recall measured against brute force on a real
corpus, a reproducible build, and no C++ toolchain requirement added to a
`cargo install`. An implementation is in scope if nothing clears it, because
a graph is a few hundred lines and the alternative is a dependency Kaus
cannot fix.

## Consequences

- **`_source` grows.** A 768-dimension `f32` vector is 3 KB a document. At a
  million documents that is 3 GB before the graph. The sizing doc's "memory
  grows with document count" line gets much steeper, and
  `docs/sizing.md` must be re-measured rather than extrapolated.
- **Quantisation is not optional at scale** and should be designed in, not
  retrofitted: `i8` is 4x smaller and is what makes the above affordable.
- **A vector cannot be a fast field**, so `script_filter` cannot read one.
  Filtering happens through the `bool` around the `knn`, which is where it
  belongs anyway.
- **Recall is a number this project must publish**, next to the latency.
  An ANN index that is fast and quietly returns the wrong neighbours is the
  failure mode, and it is invisible without a brute-force baseline. The
  differential suite already compares against OpenSearch; this needs its own
  comparison against exhaustive search on the same corpus.

[34]: https://github.com/Kaus-search/kausd/issues/34
[h]: https://lib.rs/crates/hnsw_rs
[i]: https://lib.rs/crates/instant-distance
[u]: https://docs.rs/crate/usearch/latest
[a]: https://github.com/tuned-org-uk/arrowspace-rs/issues/149
