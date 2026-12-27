# 1. Every replica holds a full copy; no sharding

**Status:** superseded by the sharding work in 0.2 · **Date:** 2026-12-11

> **Superseded.** Wagon shards. An index can be declared with `shards` and a
> `routing_field`, its shards can be placed across nodes with `shard_nodes`,
> each shard can have copies, a search without a routing key is scattered
> and merged with collection statistics summed across shards, and leadership
> of a shard can be moved. What this ADR predicted sharding would cost was
> broadly right -- the routing layer, the merging, the placement-dependent
> statistics all had to be built -- and the one cost it names that Wagon
> still does not pay is consensus: who leads a shard is recorded in the
> schema and changed by an explicit call, not agreed among nodes. See
> [sharding.md](../sharding.md), [replication.md](../replication.md) and
> [design-decisions.md](../design-decisions.md).
>
> Kept because an ADR is a record of what was decided and why, at the time.
> Deleting it would hide that the decision was made and then reversed, which
> is the most useful thing it now records.

## Context

Wagon targets workloads where the entire dataset is tens of gigabytes. Sharding exists
to let a dataset exceed one machine and to parallelise work across many. Neither
applies here. Sharding costs: a routing layer, cluster membership and consensus,
rebalancing, cross-shard query merging, and per-shard statistics that make scoring
dependent on data placement.

## Decision

Every replica holds a full copy of every index, built by independently replaying one
ordered write log. There is no sharding, no routing, no leader election and no
consensus protocol in Wagon.

## Consequences

- A single writer per index applies events in order, so no path needs retry-on-conflict.
- Replicas are interchangeable. Losing one loses nothing; scaling out adds a copy.
- BM25 IDF is computed globally rather than per shard, so scores differ from a sharded
  engine. Rank order is close; absolute scores are not. Documented prominently, because
  anyone migrating who thresholds on absolute score will be affected.
- The dataset must fit on one machine. This is the engine's defining limit and is stated
  as such rather than hidden.
- Write throughput is bounded by one writer per index, not by adding nodes. Acceptable
  for the target workload; a hard ceiling for others.
