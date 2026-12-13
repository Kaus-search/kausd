# Replication

A shard with one copy is a shard you lose with the node. Kaus lets an index
name several nodes per shard: the first leads it, the rest follow.

```json
{
  "shards": 4,
  "routing_field": "tenant",
  "shard_nodes": [["a", "b"], ["a", "b"], ["b", "a"], ["b", "a"]]
}
```

Four shards, two copies each, two nodes. `a` leads shards 0 and 1 and holds
copies of 2 and 3; `b` is the mirror image. Either node can be lost without
losing a document. The older form, one node per shard, still works and means
one copy:

```json
{ "shard_nodes": ["a", "a", "b", "b"] }
```

Every shard must have the same number of copies, no node may appear twice in
one shard, and the placement must name every shard in shard order. An index
is refused at creation otherwise, rather than half-placed.

## What a copy promises

**A write that has been acknowledged is on every copy that was reachable.**
The node leading a shard ships the write to the others *before* answering the
client, so losing it immediately afterwards does not lose the write. This is
what Elasticsearch promises too, and it costs the same round trip.

**A read is answered by the leader while it is up.** Kaus does not spread
reads over copies: a replica is a moment behind, and reading from one would
let a search miss a write that had already been acknowledged. A copy is used
when the leader does not answer, and then the search says so if anything was
missing.

**A write goes to the leader, wherever it is sent.** A node holding only a
copy of a shard forwards writes for it rather than applying them. Two nodes
applying their own writes to the same shard would give the two copies
different histories, and the next thing the leader replicated would overwrite
one of them -- a write acknowledged and then lost.

**`refresh=true` means visible on every copy**, not just the one that took
the request. A copy that had the document but had not committed it would
answer a failover search exactly as though the write had never arrived.

## What it does not promise

**There is no automatic promotion.** If the node leading a shard goes away,
searches keep working from the copies, but writes to that shard are refused
until an operator changes the placement. This is deliberate. A replica that
started accepting writes because it could not reach the leader would be a
second leader, and two leaders diverge. Choosing between them safely needs
agreement among a majority of nodes, and Kaus has no component that provides
one. Refusing a write is recoverable; silently splitting an index is not.

So a two-node mirrored cluster survives a node loss for reads and for writes
to the surviving node's own shards. It does not survive one for writes to the
shards the lost node led.

## How a copy is fed

Not "here is the write" but "here is the log from where you are", and the
copy answers with where it is now:

1. The leader sends an empty push, which asks the copy for its offset.
2. It reads its own log from there and sends up to 512 events.
3. The copy applies them and answers with the offset it wants next.
4. Repeat until the copy asks for an offset the leader has nothing past.

The leader never has to be right about where a copy is; it guesses, the copy
corrects it, and the correction is the acknowledgement. Nothing is stored
about a peer, so nothing about a peer can go stale. One shape covers the
steady state, a copy that missed a write while unreachable, and a copy that
has just restarted.

A copy that is more than 4,096 events behind is not caught up by a single
write -- that would make an unrelated client wait for the backlog. It stays
behind, reads keep going to the leader, and the next writes move it along.

A copy that cannot be reached is logged and skipped. The write is already
durable on the leader, and failing it would throw away work the client has
been told nothing about.

## Costs

Each copy multiplies the write work and the disk. A write is acknowledged
only once the copies have it, so write latency includes the slowest
reachable copy. Searches do not get faster with more copies, because Kaus
reads from the leader.

A copy applies each document by deleting its id first, where a leader does
not. It has no log of its own to tell it which documents its index already
holds, so it must assume it may be sent an event twice -- which it will be,
after a restart, until a snapshot gives it a checkpoint.
