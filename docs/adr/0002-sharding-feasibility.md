# 2. What sharding would take, and the one guarantee it breaks

**Status:** built, in 0.2 · **Date:** 2026-12-13

> **Built since.** This was written as an investigation and is now a
> description of what exists. The guarantee it identified as the one
> sharding breaks -- that scores do not depend on where a document landed
> -- is the reason the default search makes a statistics round trip
> (`dfs_query_then_fetch`) so every node scores against the same totals.
> The operations it listed as unable to be merged from parts still refuse
> without a routing key, and the error says so. See
> [sharding.md](../sharding.md) for what was built and
> [design-decisions.md](../design-decisions.md) for why each piece was
> built that way.

## Context

[ADR 0001](0001-single-machine-full-copy.md) rejected sharding for a dataset that fits
one machine. Two things have changed since, and neither of them reverses it, but both
change what the decision costs.

The first is measured. Write streams took every lock above the Tantivy index apart, and
one index still saturates at about 75,000 documents a second on 3.9 cores of a 64-core
machine, while sixteen separate indices on the same machine reach 268,380 on 18.5 cores
([throughput.md](../throughput.md)). A Tantivy index is the unit of write parallelism.
Sharding is now the only remaining way to spend the rest of the machine on writes, which
makes it a throughput question on one machine before it is ever a capacity question
across several.

The second is that "sharding" is routinely asked for as one thing when it is two, with
very different costs:

- **Local shards** — several Tantivy indices in one process, one machine. Buys write
  throughput and parallel search. Buys no capacity: one machine still caps at its own
  disk and memory.
- **Distributed shards** — data split across machines. Buys capacity, and costs cluster
  membership, rebalancing, partial-failure semantics and a query path that must return
  a useful answer when a shard is unreachable.

Local shards are a prerequisite for distributed ones: fan-out, merged statistics,
cross-shard cursors and per-shard snapshots are the same work either way.

## What was checked

Global IDF survives sharding. BM25 weights a term by its rarity in a collection, so N
shards scoring independently each believe their own slice is the whole corpus and
produce N different answers for the same document. Tantivy 0.26 has a hook for this:
`Searcher::search_with_statistics_provider` takes a `Bm25StatisticsProvider`, so each
shard can be scored against the summed statistics of all of them.

`crates/wagon-index/tests/global_idf.rs` builds 4,000 documents as one index and again as
four shards, and asserts the sharded scores match the unsharded ones to 1e-4. They do.
The same test asserts that shards scoring alone do *not* match, so it cannot pass by
accident: with the provider removed the top hit scores 6.97 against 7.70, about 9.5% out.

Aggregations merge too. `DistributedAggregationCollector` and
`IntermediateAggregationResults::merge_fruits` exist upstream for exactly this.

## The guarantee it breaks

Wagon advertises **exact** cardinality, and that is the one aggregation that does not
merge for free. Distinct counts from separate shards cannot be added — the same value
may appear in several — so merging means either shipping the distinct values themselves
between shards, which is exact but costs memory proportional to cardinality, or
switching to the approximate sketch a distributed engine normally uses, which gives up
the guarantee.

This is a product decision, not an implementation detail. Sharding Wagon while keeping
exact cardinality means paying for it in memory on every cardinality aggregation; the
cheap path quietly turns an exact number into an estimate, which is precisely the
difference the README sells.

## Decision

ADR 0001 stands: Wagon is unsharded today, and the README says so plainly. This ADR
records that the hardest unknown — scoring — has been settled in sharding's favour by
test, that aggregation merging is available upstream, and that exact cardinality is the
guarantee that has to be explicitly decided before any of it is built.

## Consequences

- Nothing about the on-disk layout or the read path changes yet.
- If sharding is built, build local shards first and keep global IDF, which the test
  above shows is achievable at no accuracy cost.
- Whoever builds it owns the cardinality decision and should change the README's
  "Aggregations are exact" section in the same change, or deliberately pay the memory.
