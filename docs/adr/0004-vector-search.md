# 4. Vector search, and the one question that is not "which HNSW"

**Status:** proposed · **Date:** 2026-12-16

## Context

[Issue #34][34] says Wagon has no vector search, "which in 2026 is the first
question most people ask", and asks for a design before much code. It names
four questions. Three have ordinary answers and one decides whether this is
part of the engine or bolted onto the side of it.

## The question that matters

Wagon exists to rank by things that change: counters updated in place, and a
compiled expression that reads them. A vector score that cannot appear *in
that expression* would make vector search a separate ranking path -- a
`knn` block whose result is either the answer or is combined with the real
ranking by a fixed formula somebody picked. That is what "bolted on" means
here, and it is worth more than the index choice.

The engine already has the shape for the answer.
`EvalContext` (`crates/wagon-collect/src/eval.rs`) hands an expression four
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

Elasticsearch has both: a top-level `knn` and a `knn` query clause. Wagon
implements the clause. A top-level block that bypasses the query tree cannot
be put inside a `bool`, which is exactly where a filtered vector search needs
to be, and cannot be wrapped by `script_score`, which is the point above.

It composes: `bool.filter` narrows, `knn` scores, `script_score` combines.

**2. A vector is a Tantivy fast field. (Corrected: see below.)**

The first version of this record said a `dense_vector` had to live in its own
store beside the index, "because a counter update must not touch the vector".
**That reasoning was wrong and is retracted.** Counters are already a separate
store -- `wagon-counters` does not reference Tantivy anywhere -- so a counter
update does not touch the Tantivy document whether the vector sits in it or
not. The answer to issue #34's question about in-place counter updates is
still "nothing happens to the vector", and it was already true without a new
store.

What a separate store would actually buy is cheaper *vector* updates: with the
vector in the document, changing it reindexes the document. That is a real
cost and a much weaker argument, because an embedding changes when the text it
embeds changes, which means reindexing anyway.

So the vector is a multi-valued fast field. It persists, snapshots and
recovers through machinery that exists and is already tested, which is worth
more here than saving a reindex on an update that is rare. The HNSW graph,
when it arrives, is built over those columns.

This is left visible rather than quietly rewritten: a decision record that
argues from a premise nobody checked is worse than no record, and this premise
was checkable in one grep.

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
a graph is a few hundred lines and the alternative is a dependency Wagon
cannot fix.

## Consequences

- **`_source` grows.** A 768-dimension `f32` vector is 3 KB a document. At a
  million documents that is 3 GB before the graph. The sizing doc's "memory
  grows with document count" line gets much steeper, and
  `docs/sizing.md` must be re-measured rather than extrapolated.
- **Quantisation is not optional at scale** and should be designed in, not
  retrofitted: `i8` is 4x smaller and is what makes the above affordable.
  *Done, for the graph and not for the column.* The HNSW graph holds `i8`
  codes and a per-vector scale; the fast field stays `f32`. That is not
  half-finishing it — the `f32` column **is** the brute-force oracle this
  record requires, and the thing the quantised graph's recall is measured
  against. Quantise the column too and the comparison that proves the index
  works stops existing. It is also what the query path rescores against, so
  a score a caller reads is the full-precision similarity on every path.
  See [vector-search.md](../vector-search.md).
- **A vector cannot be a fast field**, so `script_filter` cannot read one.
  Filtering happens through the `bool` around the `knn`, which is where it
  belongs anyway.
- **Recall is a number this project must publish**, next to the latency.
  An ANN index that is fast and quietly returns the wrong neighbours is the
  failure mode, and it is invisible without a brute-force baseline. The
  differential suite already compares against OpenSearch; this needs its own
  comparison against exhaustive search on the same corpus.

[34]: https://github.com/wagondb/wagondb/issues/34
[h]: https://lib.rs/crates/hnsw_rs
[i]: https://lib.rs/crates/instant-distance
[u]: https://docs.rs/crate/usearch/latest
[a]: https://github.com/tuned-org-uk/arrowspace-rs/issues/149
