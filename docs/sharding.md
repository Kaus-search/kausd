# What multi-machine sharding would do to the numbers

Sharding is asked for to hold more data. The question nobody asks first is what
it does to everything else, and for Kaus specifically the answer is awkward,
because most of what Kaus beats OpenSearch at today it beats *because* it is a
single process holding one copy. Distributing it spends those advantages to buy
capacity.

This page measures the part that can be measured without building it, and is
explicit about the part that can only be reasoned about.

## The measurement

`crates/kaus-index/tests/shard_fanout_cost.rs` builds 200,000 documents as one
index and again as 4, 8 and 16 shards, and runs the same queries against both,
twice over: once a query at a time on an idle machine, and once with every core
saturated by concurrent clients. Run it with

```
cargo test --release -p kaus-index --test shard_fanout_cost -- --ignored --nocapture
```

**local** means each shard scores on its own statistics, which is what
OpenSearch does by default. **global** means every shard is scored against the
summed statistics of all of them, which is what keeps scores identical to the
unsharded engine — see `tests/global_idf.rs`, which proves they match to 1e-4.

### One query at a time, idle machine

| | p50 | p95 |
|---|---:|---:|
| one index | 0.87 ms | 0.91 ms |
| 4 shards, local | 0.25 ms | 0.27 ms |
| 4 shards, global | 0.26 ms | 0.28 ms |
| 8 shards, global | 0.27 ms | 0.31 ms |
| 16 shards, global | 0.35 ms | 0.48 ms |

Sharding looks like a 3x speed-up. It is not a speed-up; it is the machine
being handed more of a job it was already capable of. Each shard searches a
fraction of the documents on its own thread, so one query uses cores that were
sitting idle. Keep this number in mind only if your production load is one
query at a time, in which case you do not have a scale problem.

### Every core busy, which is what a server does

**routed** is the third case: the query carries a key, so it goes to exactly
one shard and the other N-1 never hear about it.

| | queries/s | against the unsharded engine |
|---|---:|---:|
| one index | 10,507 | — |
| 4 shards, local | 11,542 | 1.10x |
| 4 shards, global | 11,219 | 1.07x |
| **4 shards, routed** | **44,669** | **4.25x** |
| 8 shards, local | 10,130 | 0.96x |
| 8 shards, global | 9,313 | 0.89x |
| **8 shards, routed** | **79,537** | **7.57x** |
| 16 shards, local | 7,630 | 0.73x |
| 16 shards, global | 5,462 | 0.52x |
| **16 shards, routed** | **119,169** | **11.34x** |

This is the real shape of it. With the machine saturated there is no idle core
for a fan-out to exploit, and all that is left of sharding is its cost: N
posting-list setups instead of one, N collectors, N result sets to merge. A few
shards are free — four are even slightly ahead, because smaller indices sit
better in cache. Sixteen shards cost nearly half the throughput, and **keeping
global IDF roughly doubles the penalty**, because every shard must ask every
other shard for term statistics before it can score.

The rule this gives: a query touches every shard, so every shard multiplies the
work that query costs the cluster. Scatter-gather query throughput does not
scale with machines added this way. Capacity does.

Routing changes the arithmetic completely, and it is the same machine and the
same cores in every row above. A routed query searches 1/N of the documents and
nothing merges anything, so **sharding stops spreading a query's cost and starts
dividing it**: 11.3x the throughput at sixteen shards, against 0.52x for the
same sixteen shards scattered. A factor of twenty-two separates the two ways of
sharding the same data.

The scaling is slightly sub-linear -- 11.3x rather than 16x -- because the fixed
cost of a query does not shrink with the corpus. That gap widens as shards get
smaller, so there is a point past which more shards buy nothing.

The whole of the difference is whether the query has to visit shards that
cannot contain its answer.

### Routing against filtering, which is the honest comparison

The routed figure above flatters routing, because the two sides are not
answering the same question: a routed query searches one shard and returns what
is in it, while the unsharded query searches everything. The smaller search is
quicker because it is a smaller search.

What a multi-tenant application actually writes on the unsharded engine is a
filter — `tenant = T` alongside the query — which returns exactly what a shard
routed on tenant returns. `crates/kaus-index/tests/routing_vs_filter.rs`
measures that, using the same `ConstScoreQuery(.., 0.0)` filter clause
`kaus-query` itself compiles, and asserts both sides return an identical set of
documents before reporting any timing.

| 200,000 documents, 16 tenants | queries/s | |
|---|---:|---:|
| one index, tenant filter | 5,777 | — |
| 16 shards, routed | **125,917** | **21.8x** |

Both return the same documents. The difference is all mechanism: the filtered
query walks the text query's postings across the whole corpus and throws away
fifteen sixteenths of what it finds, while the routed query never looks at
those documents at all. Filtering pays for the data it excludes; routing does
not have it to exclude.

This is the strongest case for sharding in this document, and it is also the
narrowest: it holds only where a query is naturally confined to one partition.
A search that spans tenants gets no part of it.

## What the network adds

The measurements above are all in one process. Everything a multi-machine
version does, it does on top of them.

A query here takes between 0.25 and 0.9 ms. A round trip between two machines
in the same availability zone is roughly 0.2 to 0.5 ms. **The network is the
same size as the entire query.** A distributed Kaus query is therefore not the
local number plus a little; for small, fast queries it is roughly double,
before the coordinator has merged anything.

And global IDF needs its own round trip. Term statistics must be gathered from
every shard before scoring can start, which is a second fan-out — exactly what
OpenSearch calls `dfs_query_then_fetch`, and exactly why it is not OpenSearch's
default. So the choice is:

- **Keep global IDF.** Scores stay identical to the unsharded engine and to
  what Kaus documents today. Pay two round trips per query and the throughput
  penalty in the table.
- **Drop to per-shard IDF.** One round trip, and Kaus's scoring becomes what a
  sharded engine's scoring is: dependent on where documents happen to live.
  The README's claim that IDF is global stops being true.

## What this means against OpenSearch

Kaus currently wins on memory (1.7x lighter against OpenSearch's working
floor), on indexing (1.90x at matched durability), and on query latency at p50.
Sharding across machines changes each of those, and not in Kaus's favour:

| | today | sharded across machines |
|---|---|---|
| Query latency | no coordinator, no network | coordinator plus one or two round trips, like OpenSearch |
| Query throughput | all of the machine serves the query | every query costs every shard; 0.53x–1.09x depending on shard count |
| Memory | one process, one copy | per-node overhead multiplied by node count; the fixed ~1 GB floor is paid N times |
| Scoring | global IDF, exactly | global IDF at two round trips, or per-shard IDF like everyone else |
| Exact cardinality | exact | not mergeable; pay memory proportional to cardinality or give up the guarantee ([ADR 0002](adr/0002-sharding-feasibility.md)) |
| Operations | one binary | membership, rebalancing, partial failure, a query path that must answer when a shard is down |

The honest summary: **a multi-machine Kaus converges on OpenSearch's cost
structure, because those costs are not OpenSearch being badly built — they are
what distribution costs.** What would survive is per-node efficiency: Rust and
one copy per node would still beat a JVM per node, probably by something like
the 1.7x measured here. That is a real benefit. It is not the benefit the
single-node engine currently advertises.

## The option that keeps the advantage

There is a middle path worth more than it sounds. The throughput penalty comes
entirely from *every query touching every shard*. If a query can be routed to
one shard, it disappears: the query costs what a single-node query costs, and
adding machines adds capacity and throughput together, linearly.

That requires a routing key — a tenant, a customer, a region — chosen so that
nearly every query carries one. It is what OpenSearch's `_routing` is for. For
workloads that have such a key, routed sharding keeps every advantage in the
table above, scales past one machine, and is measured at 11.3x the query
throughput at sixteen shards. For workloads that do not, scatter-gather is the
only option and the slower numbers apply.

Three things routing does not fix, which matter when choosing the key:

- **Keyless queries still scatter.** A search across every tenant pays the
  scatter-gather cost, and so does any aggregation over the whole corpus.
- **Skew is not balanced away.** Hashing a key spreads keys evenly, not
  documents. One tenant with a tenth of the corpus puts a tenth of the corpus
  on one shard and sends all of its traffic there.
- **The key is part of the data model, not configuration.** Choosing it wrongly
  is corrected by reindexing, because it decides where every document lives.

## What has not been measured

Everything involving an actual second machine. The round-trip figures here are
standard intra-zone latencies, not measurements of a Kaus cluster, because
there is no Kaus cluster to measure. Rebalancing cost, behaviour under partial
failure, and the coordinator's own overhead at high fan-out are unknown and
will not be known until something is built.
