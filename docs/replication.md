# Replication

A shard with one copy is a shard you lose with the node. Wagon lets an index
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

**A read is answered by the leader while it is up.** Wagon does not spread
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

**A copy that is promoted keeps all of it**: documents, versions and counters.
It snapshots what it holds before it records itself as the leader, because none
of that is in its own log. In the bucket mode it first fetches the newest
generation, and refuses the promotion if the bucket cannot be read.

## What it does not promise

**A node never promotes itself.** If the node leading a shard goes away,
searches keep working from the copies and writes to that shard are refused
until something outside the cluster says who leads it now. That is
deliberate. A replica that started accepting writes because it could not
reach the leader would be a second leader, and two leaders diverge;
choosing between them safely needs agreement among a majority of nodes,
and Wagon has no component that provides one. Refusing a write is
recoverable; silently splitting an index is not.

What exists instead is a promotion that something with a wider view can
ask for. `POST /v1/_cluster/promote` makes the node it is sent to the
leader of the shards it names: it rotates that node to the front of the
shard's copy list, persists the placement, reopens the index under it and
pushes the new placement to the other nodes. It refuses with a 409 while
the current leader still answers a health check, because promoting beside
a live leader is the split-brain case in one call; `"force": true`
overrides that for the case where the leader is reachable and still wrong,
and the caller is asserting it knows that. It is idempotent -- promoting a
shard this node already leads moves nothing and says so -- because
anything that retries will retry this.

**In Kubernetes, that call is made for you.** The operator watches Pod
readiness, waits out a grace period, picks the next Ready copy in
placement order and calls promote on it. It is safe for the operator to
decide what a node may not because the operator is leader-elected through
a Lease: the agreement it needs already exists in etcd, and borrowing it
is cheaper and far more trustworthy than implementing a consensus protocol
inside a search engine. See `operator/README.md`.

So: automatic failover under Kubernetes, a deliberate API call everywhere
else. Outside Kubernetes, Wagon has no automatic failover, and that is a
real limitation rather than a thing we are about to add.

**A demoted leader's unacknowledged writes are not reconciled.** A write
that reached the old leader and was not acknowledged to the client may
exist only there. When that node comes back it rejoins as a follower and
keeps its copy, so that write can still be in its index while the new
leader has never heard of it. Nothing detects or repairs this. The remedy
is the blunt one: delete that shard's data and let it be rebuilt from a
backup. The window is small -- replication is synchronous, so an
acknowledged write is on every copy -- but it is not zero, and OpenSearch
closes it with sequence numbers and a resync that Wagon does not have.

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
reachable copy. Searches do not get faster with more copies, because Wagon
reads from the leader.

A copy applies each document by deleting its id first, where a leader does
not. It has no log of its own to tell it which documents its index already
holds, so it must assume it may be sent an event twice -- which it will be,
after a restart, until a snapshot gives it a checkpoint.

# The other mode: replication through a bucket

Everything above describes the default, where the node leading a shard
pushes each write to every copy and waits for all of them. There is a
second mode, turned on with `--replication-repo <name>`, naming a
repository registered with `PUT /v1/_snapshot/{repo}`. It is the trade
Quickwit makes, and it is a different system rather than a tuning of the
first.

| | `--replication-repo` unset (default) | `--replication-repo <name>` |
|---|---|---|
| How a copy gets a write | the leader pushes it | the copy reads it from the bucket |
| When the client is answered | after every copy has it | as soon as the leader has it |
| Cost of a write | one round trip per copy | nothing beyond a single node's write |
| How far behind a copy is | never | up to publish + poll interval |
| Where durability comes from | the number of machines holding a copy | the bucket |
| Cost when idle | nothing | one LIST per followed shard per poll |
| Read your own write from another node | yes | no |

## What is in the bucket

One prefix per shard -- the physical shard name, `{index}${shard}` -- and
under it one directory per generation, named `gen-` followed by the log
offset it covers, zero-padded to twenty digits.

The padding is load-bearing. A bucket listing comes back sorted as text,
and that listing is the only record of which generation is newest. Without
the padding, `gen-9` would sort after `gen-10` and a follower would restore
an older generation over a newer one, losing documents that had already
been published, with nothing anywhere reporting an error.

There is no metastore and no pointer object. The listing is the metadata.
That costs a LIST per poll per shard, which is this mode's standing bill
and the reason the poll interval is not a second. A pointer object would
make it a GET and would also make it possible for the pointer to name a
generation that was never finished; a listing cannot, because a generation
is not visible until it is complete.

A generation carries the schema alongside the segments, for the same
reason a backup does: a node that has never held the index has no other
way to know what the fields mean.

Anything in the bucket that is not named `gen-<digits>` is ignored. A
backup taken by hand through the same repository sits beside the
generations and is never restored over a live shard, which is the failure
this strict parse exists to prevent.

## What a follower does

Every `--poll-interval` seconds it lists each shard it follows, compares
the newest generation there with the newest it already has on disk, and
fetches the difference. A fetched generation is opened by reopening the
index, which is the same path a restart takes -- so a follower converges on
exactly what a fresh node reading the same bucket would hold, rather than
on some incrementally-arrived-at state that only this process could
produce.

A follower in this mode never applies a write. One sent to it, by itself or in
a `_bulk`, goes to the leader and the leader's answer comes back.

## What it does not promise

**A node never promotes itself.** If the node leading a shard goes away,
searches keep working from the copies and writes to that shard are refused
until something outside the cluster says who leads it now. That is
deliberate. A replica that started accepting writes because it could not
reach the leader would be a second leader, and two leaders diverge;
choosing between them safely needs agreement among a majority of nodes,
and Wagon has no component that provides one. Refusing a write is
recoverable; silently splitting an index is not.

What exists instead is a promotion that something with a wider view can
ask for. `POST /v1/_cluster/promote` makes the node it is sent to the
leader of the shards it names: it rotates that node to the front of the
shard's copy list, persists the placement, reopens the index under it and
pushes the new placement to the other nodes. It refuses with a 409 while
the current leader still answers a health check, because promoting beside
a live leader is the split-brain case in one call; `"force": true`
overrides that for the case where the leader is reachable and still wrong,
and the caller is asserting it knows that. It is idempotent -- promoting a
shard this node already leads moves nothing and says so -- because
anything that retries will retry this.

**In Kubernetes, that call is made for you.** The operator watches Pod
readiness, waits out a grace period, picks the next Ready copy in
placement order and calls promote on it. It is safe for the operator to
decide what a node may not because the operator is leader-elected through
a Lease: the agreement it needs already exists in etcd, and borrowing it
is cheaper and far more trustworthy than implementing a consensus protocol
inside a search engine. See `operator/README.md`.

So: automatic failover under Kubernetes, a deliberate API call everywhere
else. Outside Kubernetes, Wagon has no automatic failover, and that is a
real limitation rather than a thing we are about to add.

**A demoted leader's unacknowledged writes are not reconciled.** A write
that reached the old leader and was not acknowledged to the client may
exist only there. When that node comes back it rejoins as a follower and
keeps its copy, so that write can still be in its index while the new
leader has never heard of it. Nothing detects or repairs this. The remedy
is the blunt one: delete that shard's data and let it be rebuilt from a
backup. The window is small -- replication is synchronous, so an
acknowledged write is on every copy -- but it is not zero, and OpenSearch
closes it with sequence numbers and a resync that Wagon does not have.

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
reachable copy. Searches do not get faster with more copies, because Wagon
reads from the leader.

A copy applies each document by deleting its id first, where a leader does
not. It has no log of its own to tell it which documents its index already
holds, so it must assume it may be sent an event twice -- which it will be,
after a restart, until a snapshot gives it a checkpoint.

# The other mode: replication through a bucket

Everything above describes the default, where the node leading a shard
pushes each write to every copy and waits for all of them. There is a
second mode, turned on with `--replication-repo <name>`, naming a
repository registered with `PUT /v1/_snapshot/{repo}`. It is the trade
Quickwit makes, and it is a different system rather than a tuning of the
first.

| | `--replication-repo` unset (default) | `--replication-repo <name>` |
|---|---|---|
| How a copy gets a write | the leader pushes it | the copy reads it from the bucket |
| When the client is answered | after every copy has it | as soon as the leader has it |
| Cost of a write | one round trip per copy | nothing beyond a single node's write |
| How far behind a copy is | never | up to publish + poll interval |
| Where durability comes from | the number of machines holding a copy | the bucket |
| Cost when idle | nothing | one LIST per followed shard per poll |
| Read your own write from another node | yes | no |

## What is in the bucket

One prefix per shard -- the physical shard name, `{index}${shard}` -- and
under it one directory per generation, named `gen-` followed by the log
offset it covers, zero-padded to twenty digits.

The padding is load-bearing. A bucket listing comes back sorted as text,
and that listing is the only record of which generation is newest. Without
the padding, `gen-9` would sort after `gen-10` and a follower would restore
an older generation over a newer one, losing documents that had already
been published, with nothing anywhere reporting an error.

There is no metastore and no pointer object. The listing is the metadata.
That costs a LIST per poll per shard, which is this mode's standing bill
and the reason the poll interval is not a second. A pointer object would
make it a GET and would also make it possible for the pointer to name a
generation that was never finished; a listing cannot, because a generation
is not visible until it is complete.

A generation carries the schema alongside the segments, for the same
reason a backup does: a node that has never held the index has no other
way to know what the fields mean.

Anything in the bucket that is not named `gen-<digits>` is ignored. A
backup taken by hand through the same repository sits beside the
generations and is never restored over a live shard, which is the failure
this strict parse exists to prevent.

## What a follower does

Every `--poll-interval` seconds it lists each shard it follows, compares
the newest generation there with the newest it already has on disk, and
fetches the difference. A fetched generation is opened by reopening the
index, which is the same path a restart takes -- so a follower converges on
exactly what a fresh node reading the same bucket would hold, rather than
on some incrementally-arrived-at state that only this process could
produce.

A follower in this mode never receives a write. A `_bulk` sent to it is
forwarded to the leader; a single-document write is refused with a message
naming the leader, because the single-document routes do not forward. That
asymmetry is a gap, not a design: use `_bulk`, or write to the leader.

## What it does not promise

**A search on a follower can miss a document a search on the leader would
find.** There is no setting that makes that window zero, because the whole
saving comes from not waiting. For logs, metrics, archives and anything
else where the question is "what happened", that is the right trade. For
anything that reads its own write from a different node, it is the wrong
one, and the default mode is there for that.

**A write acknowledged by the leader and not yet published is on one
machine only.** It is in that machine's write-ahead log and will survive a
restart, but not the loss of the disk. In the default mode the same write
is on every copy before the client hears about it. If you cannot lose the
last `--publish-interval` of writes to a disk failure, this mode is not for
you, or the interval has to be small enough that you can.

**Generations are pruned.** The leader keeps `--snapshot-retain` of them,
at least two. A follower that has been off for longer than that comes back
to find the generation it wanted gone; it takes the newest instead, which
is correct, but means there is no way to replay a specific point in time
from the bucket. Backups are for that.
