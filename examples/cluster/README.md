# A three-node cluster you can run

```bash
docker compose up -d --build
./setup.sh
```

The single-node `docker-compose.yml` at the repository root is the right
shape for a laptop, and it shows none of the interesting part. Sharding,
routing, scatter-gather and what happens when a node dies all need more than
one node. This directory is so that part can be run in one command too.

## What makes a cluster a cluster

Two environment variables, and nothing else:

| | |
|---|---|
| `WAGON_NODE_ID` | what this node calls itself |
| `WAGON_PEERS` | `a=http://wagon-a:8080,b=...` — where the others are |

Each node lists **the others, not itself**. `wagond` refuses a peer list naming
its own id, and says why: nothing filters the local node out of a fan-out, so
it would end up sending itself the writes it already owns.

There is **no discovery protocol, no gossip, no membership list to join and no
cluster state to agree on.** A node learns the cluster from its flags.

That is a deliberately smaller thing than Elasticsearch has, and the cost is
real: you cannot add a node by starting it. The benefit is that there is no
split brain to reason about, no minimum master nodes to get wrong, and a node
that starts alone is immediately useful. For a cluster that changes shape
often, the [Helm chart](../../deploy/) templates all of this from one value.

A placement naming a node that `WAGON_PEERS` does not mention is refused **when
the index opens**, not at the first request that needs it. A typo there is a
deployment mistake, and boot is a cheaper place to find it than traffic.

## Where the data goes

`setup.sh` creates four shards over three nodes:

```
shard   0     1     2     3
node    a     b     c     a
```

Four and three do not divide, so node `a` holds two shards. Nothing
rebalances that later — the placement is stated and kept. A shard is a
Tantivy index with its own write-ahead log; the node that owns it is the only
one that writes it.

`routing_field: "tenant"` is what makes this worth doing — but **routing is
something you pass, not something inferred from your query.** `?routing=acme`
hashes to one shard and asks one node. A `term` query on `tenant` with no
`routing` parameter looks equivalent and is not: the engine does not read your
query to guess a shard, so that one asks every node and merges.

## Three things worth trying

**Write a batch to any node.** `setup.sh` sends every document to node *A* in
one `_bulk`, including the ones belonging to shards on *B* and *C*. The batch
is sorted by owning node and sent on, one request per node, so a client needs
one address and not the topology.

A **single** `POST /_doc` is different: it is refused by a node that does not
own that document's shard, and the error names the node that does. Use `_bulk`
against a sharded index — even for one document.

**Watch a search narrow.** `_search?routing=acme` touches one shard. The same
search without it touches all four. Both come back merged and ranked, and from
the client's side they look identical — the difference is what it cost, and
what it needs to be alive.

**Stop a node.**

```bash
docker stop wagon-c
```

A search **routed** to a tenant on `a` or `b` still answers, because its shard
is alive and it never needed `c`. One routed to a tenant on `c`, and any
unrouted search, **fails and says which shard is missing** — it does not
quietly return fewer results. That is the honest answer when there is no
replica, and quietly succeeding with part of the data is the failure mode that
makes a search engine untrustworthy.

Pass `allow_partial_search_results=true` to accept the incomplete answer; it
comes back marked `timed_out`. Give a shard two nodes in `shard_nodes` and it
survives instead of either.

```bash
docker start wagon-c
```

It rejoins by starting. There is nothing to re-add it to.

## Not shown here

Replication, authentication, TLS and snapshots. Each has its own section in
[docs/deployment.md](../../docs/deployment.md), and all of them want a
`wagond` behind something, which is more than an example should assume.
