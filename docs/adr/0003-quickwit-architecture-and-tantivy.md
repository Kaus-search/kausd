# 3. Quickwit's architecture, and whether to leave Tantivy

**Status:** decided, no change · **Date:** 2026-12-15

## Context

Two questions get asked together, usually as one: *should Wagon adopt
Quickwit's architecture for replication and scale, and should it move off
Tantivy to do it?*

They cannot both be answered yes, because **Quickwit is built on Tantivy**.
Both come from the same authors. Adopting Quickwit's architecture means
staying on Tantivy, and leaving Tantivy means giving up the thing the
question was asking for. The rest of this record is about whether the
architecture itself is worth borrowing, and it is more interesting than the
naming confusion suggests.

## What Quickwit's architecture actually is

Indexers build **immutable splits** -- self-contained Tantivy indices -- and
upload them to object storage. Searchers are stateless and read splits
directly from that storage. Because a split never changes, any number of
searchers may read the same one at once, and a searcher can be added or
removed in seconds because it holds nothing.

It is an excellent design, and for logs and traces it is close to the right
answer: that data arrives once, is never corrected, and is queried by time
range. Decoupling compute from storage turns a capacity problem into a
billing problem.

## Why Wagon cannot adopt it wholesale

**Quickwit does not support in-place document updates, and its maintainers
have said it is not on the roadmap.** Splits are immutable by design.
Replacing a document means marking the old one deleted and indexing a new
one. Deletes exist for compliance, are documented as expensive, and are
recommended at a rate of a few per hour or day.

Wagon exists to do the opposite. The first line of its own front page is
*"a like changes the ranking, nothing is reindexed"*: a counter is updated
in place, thousands of times a second, without touching the document. On an
immutable-split architecture every one of those updates is a delete plus a
reindex -- the exact cost Wagon was built to avoid.

Adopting Quickwit's model would not improve Wagon. It would delete the reason
Wagon exists and leave a worse Quickwit.

## Why the replication comparison also does not favour it

This was already settled in a different form. [Issue #42][42] asked whether
S3 replication could replace replication between nodes and concluded no, for
a reason that is about consistency rather than durability: a Tantivy index is
many files plus a `meta.json` naming them, S3 replication is asynchronous and
per-object with no ordering, so a destination bucket can hold a manifest
naming a segment that has not arrived. That is not a lagging replica, it is a
corrupt one, and nothing reports which it is.

Wagon replicates through a shared log with monotonic offsets, so a follower's
lag is a number an operator can read and alert on. Quickwit does not need
that property because its splits are immutable and complete when they land --
a consistency problem it designed away rather than solved. Wagon cannot design
it away while documents mutate.

## What is worth taking

The decoupling is worth taking **for the part of Wagon that is already
immutable**, and that separation already exists in the code: counters live in
`wagon-counters`, sharded and mutable, entirely outside the Tantivy index. The
index itself is append-and-merge and behaves much like a split.

That suggests the shape of a future change, not made here:

- Cold or archival shards, which no longer take writes, could live on object
  storage and be served by stateless readers. This is Quickwit's design
  applied to the subset of the data it fits.
- Hot shards keep the log-based replication, because they mutate.
- Counters never go to object storage under any variant, because they are the
  mutable thing.

[Issue #33][33] -- separating *visible* from *durable* -- is the nearer and
larger win, and it is independent of all of this.

## Decision

**Stay on Tantivy. Do not adopt the immutable-split architecture for hot
data. Revisit object storage only for shards that have stopped taking
writes.**

Leaving Tantivy was considered and rejected on the plainest ground available:
nobody has named a thing Wagon needs that Tantivy refuses to do. The engine's
differentiator -- in-place counters and compiled expression ranking -- is
already implemented *outside* Tantivy, in `wagon-counters` and `wagon-expr`. A
rewrite onto another substrate would risk everything that works and recover
nothing that is currently blocked.

## Consequences

- The pitch should not claim object-storage economics. Wagon trades a
  stateless-searcher story for in-place mutability, and that trade should be
  stated rather than hidden -- a reader comparing Wagon to Quickwit on cost
  per terabyte of logs should be told to use Quickwit.
- "Scales like Quickwit" is not a claim Wagon can make. "Replication whose lag
  is a number you can alert on" is, and it is the more useful one for a
  serving index.
- If cold-shard offload is built, it needs its own ADR: the question of what
  makes a shard cold enough to stop being writable is a product decision
  before it is an engineering one.

[33]: https://github.com/wagondb/wagondb/issues/33
[42]: https://github.com/wagondb/wagondb/issues/42
