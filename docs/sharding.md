# What multi-machine sharding would do to the numbers

Sharding is asked for to hold more data. The question nobody asks first is what
it does to everything else, and for Wagon specifically the answer is awkward,
because most of what Wagon beats OpenSearch at today it beats *because* it is a
single process holding one copy. Distributing it spends those advantages to buy
capacity.

This page measures the part that can be measured without building it, and is
explicit about the part that can only be reasoned about.

## The measurement

`crates/wagon-index/tests/shard_fanout_cost.rs` builds 200,000 documents as one
index and again as 4, 8 and 16 shards, and runs the same queries against both,
twice over: once a query at a time on an idle machine, and once with every core
saturated by concurrent clients. Run it with

```
cargo test --release -p wagon-index --test shard_fanout_cost -- --ignored --nocapture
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
routed on tenant returns. `crates/wagon-index/tests/routing_vs_filter.rs`
measures that, using the same `ConstScoreQuery(.., 0.0)` filter clause
`wagon-query` itself compiles, and asserts both sides return an identical set of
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
same size as the entire query.** A distributed Wagon query is therefore not the
local number plus a little; for small, fast queries it is roughly double,
before the coordinator has merged anything.

And global IDF needs its own round trip. Term statistics must be gathered from
every shard before scoring can start, which is a second fan-out — exactly what
OpenSearch calls `dfs_query_then_fetch`, and exactly why it is not OpenSearch's
default. The choice was between:

- **Keep global IDF.** Scores stay identical to the unsharded engine and to
  what Wagon documents elsewhere. Pay two round trips per query and the
  throughput penalty in the table.
- **Drop to per-shard IDF.** One round trip, and Wagon's scoring becomes what a
  sharded engine's scoring is: dependent on where documents happen to live.
  The claim that IDF is global stops being true.

It was settled by making it the caller's, with the safe one as the default:
global IDF unless the request asks for the other. See
[Choosing what a scattered search costs](#choosing-what-a-scattered-search-costs).

## What this means against OpenSearch

Wagon currently wins on memory (1.7x lighter against OpenSearch's working
floor), on indexing (1.90x at matched durability), and on query latency at p50.
Sharding across machines changes each of those, and not in Wagon's favour:

| | today | sharded across machines |
|---|---|---|
| Query latency | no coordinator, no network | coordinator plus one or two round trips, like OpenSearch |
| Query throughput | all of the machine serves the query | every query costs every shard; 0.53x–1.09x depending on shard count |
| Memory | one process, one copy | per-node overhead multiplied by node count; the fixed ~1 GB floor is paid N times |
| Scoring | global IDF, exactly | global IDF at two round trips by default, or per-shard IDF like everyone else with `search_type=query_then_fetch` |
| Exact cardinality | exact | not mergeable; pay memory proportional to cardinality or give up the guarantee ([ADR 0002](adr/0002-sharding-feasibility.md)) |
| Operations | one binary | membership, rebalancing, partial failure, a query path that must answer when a shard is down |

The honest summary: **a multi-machine Wagon converges on OpenSearch's cost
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

## What a shard costs to write to, and why it stopped costing that

This document first said that a sharded index gives up most of its write
throughput and that nothing could be done: every shard is a complete index
with its own write-ahead log, so a bulk request split sixteen ways ends in
sixteen fsyncs, and sixteen fsyncs to one device serialise inside the device.

That was wrong, and the way it was wrong is worth keeping. The microbenchmark
behind it timed fsyncs that APFS was serving from cache, so it measured 0.04
ms and concluded the syscall could not be the cost. Running the same sharded
and unsharded comparison on a RAM disk settled it the other way: with no real
disk in the picture, **sixteen shards are 1.25x faster than one** at identical
durability. Sharding is inherently faster at writing -- sixteen writers, each
with a sixteenth of the work. Everything below that was overhead paid per
shard.

Two things were paying it, measured over 200,000 documents with a sync on
every write and a one-second commit:

| 16 shards | docs/s | 1 shard, same run | ratio |
|---|---:|---:|---:|
| as first shipped | 11,697 | 56,870 | 0.21x |
| writer budget divided | 29,415 | 56,870 | 0.52x |
| and the log shared | 39,761 | 58,348 | 0.68x |
| and commits every 60s instead of 1s | 54,000 | 58,645 | 0.92x |
| and no log sync either | 59,337 | 58,645 | 1.01x |

Each row is paired with a one-shard run from the same sitting, because the
machine drifts a few percent between them and the ratio is the point. The
last two rows weaken the freshness and durability settings to show where the
remaining cost sits; they are not configurations to compare against anything
else.

**The writer budget.** `--writer-threads` is what the operator is willing to
spend on an index, not what each of its shards may spend. Each shard was
taking the whole figure, so sixteen shards asked for thirty-two threads on a
ten-core machine and spent their time in the scheduler.

**The log.** Shards now share one write-ahead log per index per write stream.
A request is one append run and one flush however many shards it touched.
The writers stay separate -- one per shard, each fencing on the shared log's
offsets -- and a record names the shard it belongs to, so every writer sees
every record and advances past the ones that are not its own. Concurrency
does not substitute for this: sixteen clients writing at once still measured
0.20x before the change, so it was a workload cost rather than an artefact of
driving the load from one sequential client.

**Commits are what is left**, and they are the whole of it: relaxing the
commit interval alone recovers the gap to 0.92x, and relaxing the log sync as
well reaches 1.01x. Sixteen Tantivy commits a second against one,
each with a fixed cost that does not shrink because the shard holds a
sixteenth of the documents. There is no trick here that keeps the freshness
contract: sixteen independent indexes each fresh within a second is sixteen
commits a second. It is the honest price of local sharding, it is about 32%,
and it is paid in disk rather than CPU.

## Spreading an index across machines: what works now

An index can say which node holds each of its shards:

```json
{
  "name": "posts",
  "shards": 4,
  "routing_field": "tenant",
  "shard_nodes": ["a", "a", "b", "b"]
}
```

Each node is started with its own name and the addresses of the others:

```
wagond --node-id a --peer b=http://10.0.0.2:9200 ...
wagond --node-id b --peer a=http://10.0.0.1:9200 ...
```

Placement lives in the schema rather than in each node's configuration so
that every node reads the same answer. Two nodes configured separately could
disagree about where a document belongs, and there is no protocol here for
noticing that they have; one copy of the placement, read by all of them,
cannot disagree with itself.

A node opens the shards named for it and nothing else -- the other shards'
directories are never created on it, so it never holds or writes data another
node owns. A request routed to a shard it holds is served exactly as it was
before any of this existed, at the same cost.

A request can go to any node. One that routes to a shard this node does not
hold is sent on to the node that does, and its answer comes back unchanged --
so a client does not need to know the placement, only a routing key. A bulk
request is sorted by node and each node's share sent in one request, all of
them in flight together, so a batch split three ways costs one round trip
rather than three.

Forwarding is one hop, never two. A forwarded request carries a header saying
which node sent it, and a node that receives one answers or refuses it rather
than passing it on. If two nodes somehow read different placements -- one with
a stale schema -- the request fails saying exactly that, instead of going
round between them until something times out.

A search that names no routing key is answered too. The node it arrives at
becomes the coordinator: it works out which nodes hold which shards, asks each
for the shards it holds, and merges what comes back. The scores are comparable
because every node is handed the same collection statistics to score against
— see below — and the paging is applied once over the merged list rather than
once per node.

What still refuses is the work that needs every shard and cannot be put back
together from each shard's finished results. Answering those from the shards
that happen to be local would be a partial answer reported as a whole one: a
size short by the other nodes' documents, a get reporting a document absent
when it is only elsewhere.

| | on an index spread across nodes |
|---|---|
| routed search | answered, here or by the node that holds the shard |
| **unrouted search** | **answered: scattered to every node and merged, with global IDF by default** |
| routed write, bulk | answered; a bulk is split by node and each share sent once |
| write, get, multi-get, update or delete by id, with no routing field | answered by the node the id names |
| refresh | reaches every node, and says how many did not answer |
| aggregations, an explicit sort, `search_after`, count | answered, exactly: merged from every shard |
| collapse, cursors, scroll | refused unless routed |
| index statistics | refused: a smaller number is not a partial number |
| get by id, with a routing field | refused: "not found" and "not here" are different answers |
| delete by query, and update or delete by id with a routing field | refused: no single node can apply them |
| an index naming no nodes | unchanged, in every respect |

Aggregations used to be on the refusing row, for a reason that was half right.
They cannot be merged from what each shard *finishes* with: an average has lost
its count, and `terms` buckets have lost the tail each shard trimmed. They can
be merged from what each shard has before it finishes, so that is what a node
sends: every bucket, untrimmed, and the parts of an average rather than the
average. The coordinator merges those and renders once, and the answer is the
one a single shard would have given. The price is size. A `terms` or a
`cardinality` over a field with a million values sends a million values from
each node, where Elasticsearch would send a few and be approximately right.

Collapse can still return one group twice, and a cursor describes a position in
one reader, so those two refuse and the error says to pass `routing`. For deep
paging without one, use `search_after`.

Both surfaces scatter. `POST /v1/indices/{index}/_search` and the
Elasticsearch-compatible `GET|POST /{index}/_search` take the same path and
read the same two parameters below, with the same defaults.

This was not true until recently: the Elasticsearch route went straight to
the engine on the node it reached, so the same unrouted search was answered
through `/v1` and refused through `/{index}/_search`. That made Wagon a
drop-in replacement only for callers who knew to stop being one. The two
now share one function for reading the parameters, so they cannot drift back
into disagreeing about what the default is -- the kind of difference nobody
finds until the scores do not match.

### Choosing what a scattered search costs

| Query parameter | Default | What it decides |
|---|---|---|
| `search_type` | `dfs_query_then_fetch` | The default makes a statistics round trip first: every node reports the document frequencies of the query's terms, those are summed, and the second trip hands every node the same totals to score against. `query_then_fetch` skips it and lets each node score against what it holds. Any other value is a 400 that explains both. |
| `allow_partial_search_results` | `false` | Whether to answer at all when a node does not reply and no other copy of its shards answers either. |

`dfs_query_then_fetch` is the default because the alternative is wrong in a way
that is hard to see. A node holding a sixteenth of the corpus computes `idf`
from a sixteenth of the occurrences, so its scores are on a different scale
from another node's; merge them and a term that is common overall but rare on
one node drags that node's documents to the top of every page. The shape of
that error depends on how documents happened to land, which is why the same
query over the same data can come back in a different order after a reindex.
Elasticsearch accepts this by default and describes the result as usually close
enough, which it usually is and sometimes is not. The price of not accepting it
is one extra round trip, and `query_then_fetch` is how to decline to pay it.

Not every term can be collected in that first trip. A `fuzzy`, `regexp`,
`prefix` or `wildcard` query does not know its terms until it walks each
segment's dictionary, so there is nothing to ask for and those terms fall back
to each node's own statistics — which is what Elasticsearch does for every
term.

`allow_partial_search_results` is the one place Wagon deliberately departs from
Elasticsearch's default rather than copying it. Elasticsearch defaults it to
true: a search that lost a shard returns 200, the reachable shards' hits, and a
count of failed shards somewhere in the body, which almost nothing reads. A
search missing a shard's documents is not a slower search, it is a different
answer, and the caller cannot tell. So Wagon refuses by default, and the error
names the shards that could not be read and says how to ask for the incomplete
answer instead. Ask for it and the response comes back marked
`timed_out: true`, because the one thing worse than a partial answer is a
partial answer that looks complete.

A node that does not answer is not immediately a lost shard. If another node
holds a copy of that shard the coordinator tries it, and only a shard with no
copy left reaches either behaviour above — see
[replication.md](replication.md).

Two things about a bulk that crosses nodes are worth saying plainly. Each
node's share is its own run and so its own atomic unit, which means such a
request can half-succeed; the items say which parts did, as they always have,
and there is no cross-node rollback. And a node that cannot be reached fails
its own operations and nobody else's, rather than failing the whole request
and discarding work the other nodes have already made durable.

So what works today is **routed distribution**, with scatter-gather as the
fallback rather than the plan: an index with a routing key that nearly every
request carries scales across machines, and adding machines adds capacity and
throughput together. That is the mode this document argues is the one worth
having. A search without a key is now answered rather than refused, but it
still costs every node a search and the coordinator a merge, which is the
arithmetic at the top of this page. Building it did not make it cheap.

## Moving a shard between machines

Placement lives in the index's schema as `shard_nodes`, and one call moves a
shard, with its data, to a node that may never have held the index:

```
POST /v1/indices/{index}/_schema
{"op": "relocate", "shard": 1, "from": "node-a", "to": "node-b"}
```

The response reports `files` and `bytes` copied, and `not_told` -- the nodes
that could not be reached to be told the new placement, so a partial
announcement is visible rather than silent.

What is checked, over real nodes, in
`crates/wagon-api/tests/relocation.rs`:

| Case | What it means for an operator |
|---|---|
| `a_shard_moves_to_a_node_that_did_not_have_the_index` | Adding a machine is a move, not a reindex |
| `draining_a_node_moves_its_last_shard_and_leaves_nothing_behind` | A node can be emptied before it is taken away |
| `a_query_is_served_correctly_throughout_a_move` | No read downtime, and no half answer |
| `writes_are_refused_clearly_while_a_shard_is_being_copied` | A write during a move fails loudly, never silently |
| `a_move_interrupted_partway_leaves_no_half_shard` | A crash mid-copy is recoverable |
| `every_node_learns_where_the_shard_went` | No node keeps routing to the old placement |
| `two_moves_at_once_do_not_undo_each_other` | Moves of one index run one at a time; the second is refused with a 409 |
| `a_move_nobody_is_driving_lets_writes_through_again` | Restarting the node that drives a move costs seconds of refused writes |
| `a_shard_that_comes_back_is_not_given_its_old_writes_again` | A shard can return to a node it was on before |
| `a_move_that_cannot_work_is_refused_before_anything_is_copied` | A bad move costs nothing |

`scripts/move_shards.py` does the same under load: it moves shards between three
nodes while clients write and count, kills nodes in the middle of moves, and
then reads every document and counter back. CI runs it.

**Nothing triggers a move on its own.** There is no watcher, no disk
watermark, no automatic drain when a node stops answering. For a planned
change -- adding a machine, retiring one -- that is a script around a
documented call. For an unplanned failure it is a page, where OpenSearch
would have begun reallocating by itself. Deciding *when* is the piece that
does not exist.

Relocation also moves a shard rather than splitting one, so changing
`number_of_shards` is still a reindex, and it moves one shard per call.

## What has not been measured

Everything involving an actual second machine. The round-trip figures here are
standard intra-zone latencies, not measurements of a Wagon cluster, because
there is no Wagon cluster to measure. Rebalancing cost, behaviour under partial
failure, and the coordinator's own overhead at high fan-out are unknown and
will not be known until something is built.
