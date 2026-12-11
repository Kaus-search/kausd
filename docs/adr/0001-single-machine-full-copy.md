# 1. Every replica holds a full copy; no sharding

**Status:** accepted · **Date:** 2026-12-11

## Context

Kaus targets workloads where the entire dataset is tens of gigabytes. Sharding exists
to let a dataset exceed one machine and to parallelise work across many. Neither
applies here. Sharding costs: a routing layer, cluster membership and consensus,
rebalancing, cross-shard query merging, and per-shard statistics that make scoring
dependent on data placement.

## Decision

Every replica holds a full copy of every index, built by independently replaying one
ordered write log. There is no sharding, no routing, no leader election and no
consensus protocol in Kaus.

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
