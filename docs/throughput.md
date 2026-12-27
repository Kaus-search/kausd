# Indexing throughput: where it goes, and what fixed it

Wagon indexed at about 34,000 documents a second on a 64-core machine, using
1.7 cores. The other 62 were idle. This page is how that was found, the two
defects behind it, and what the numbers are now.

It is also a worked example of a rule this project keeps returning to: measure,
do not reason. Every hypothesis below that came from thinking about the code was
wrong, and every one that came from an instrument was right.

- [The symptom](#the-symptom)
- [What it was not](#what-it-was-not)
- [What it was](#what-it-was)
- [Write streams](#write-streams)
- [The commit that multiplied](#the-commit-that-multiplied)
- [The commit that was also an fsync](#the-commit-that-was-also-an-fsync)
- [The delete that came back](#the-delete-that-came-back)
- [The tombstone nobody needed](#the-tombstone-nobody-needed)
- [Where the ceiling actually is](#where-the-ceiling-actually-is)
- [Running it yourself](#running-it-yourself)

---

## The symptom

One index, 2,000,000 documents of about 630 bytes, loaded over HTTP in bulk
requests of 2,000, against a 64-vCPU machine with 1.3 TB of RAM and four SSDs in
a stripe.

```
34,205 docs/s     173% CPU     1.7 of 64 cores
```

At that rate a billion documents takes about eight hours. The machine is not
short of anything: not cores, not memory, not disk. Something is serializing.

## What it was not

Four hypotheses, each cheap to test, each wrong.

**Not the client.** More concurrent loaders changed nothing.

| Concurrent clients | docs/s |
|---:|---:|
| 1 | 29,524 |
| 4 | 33,947 |
| 16 | 33,641 |
| 64 | 33,458 |

**Not the indexing threads.** Raising `--writer-threads` from 2 to 8 made it
slower (28,063), because each thread seals a segment of its own at every commit
and the extra segments cost more to merge than the parallelism gains.

**Not durability.** `--wal-sync never` gave 31,044 against `always`'s 29,524 --
inside the noise. The fsync was not what anything was waiting for.

**Not the shutdown path.** A SIGTERM was handled in one second.

The rest were tested later, once write streams existed and the first lock was
gone. All of them looked right from reading the code. None of them were.

**Not the shared body file.** Document bodies from every stream go into one
file behind one mutex. Building with the body file disabled entirely, so
bodies stayed in the heap: 66,772 docs/s against 65,044 with it. The sharded
body file that reading would have justified was never written.

**Not more indexing threads, even given the memory to use them.** The first
test of this was confounded -- the indexing buffer is divided across the
threads, so raising the count quietly shrank each thread's share to the
15 MB minimum and made it worse. Held at 128 MB a thread: two threads gave
67,566 docs/s, four gave 67,988.

**Not the fsync** — *the write-ahead log's*. Three durability settings at
sixteen streams: `always` 67,646, `interval` 59,580, `never` 59,016. The
strictest was the fastest, which is another way of saying the difference is
noise. Say which fsync, because there is a second one and it was not
measured here: the one inside a Tantivy commit, which scales with the shard
count rather than the write rate. See
[the commit that was also an fsync](#the-commit-that-was-also-an-fsync).

**Not the uncommitted-writes map** -- the one real find that changed nothing.
`pending_docs` was a single mutex taken for every indexed document, holding a
clone of it. Sharding it sixty-four ways: 68,214 against 67,277. It was a
genuine global lock and removing it moved nothing, because something behind it
was already the limit.

Five hypotheses, five instruments, five wrong answers. The sixth was right, and
it only came from asking a different question.

A `perf` profile said where the time actually went: 4.8% in
`_raw_spin_unlock_irqrestore` on the tokio workers, which is what lock
contention looks like from the kernel's side, and 2.2% in `ZSTD_createCCtx` --
a compression context allocated per document.

## What it was

One mutex. `IndexCtx` held a single `write_lock`, taken for an entire bulk
request. Inside it, per document: two string allocations, a doc-store lookup, a
JSON serialization for the log, a fresh ZSTD context, the body compression, the
log append, and the submit to Tantivy. At 2,000 documents and 58 ms a request,
that lock was held essentially all the time.

Two measurements settled what to do about it.

**Separate indices scale.** Sixteen independent indices, each with its own lock,
on the same machine and the same corpus:

| Indices | docs/s | CPU | Scaling |
|---:|---:|---:|---:|
| 1 | 34,205 | 173% | 1.0x |
| 4 | 103,623 | 526% | 3.0x |
| 16 | 310,504 | 1413% | 9.1x |

So the engine above Tantivy was the constraint, not Tantivy.

Two million documents at 310,504 docs/s is a six-second run, which is not long
enough to have any merging in it and so not a number to plan with. Repeated
later on twenty million it settles at 268,380 — see
[where the ceiling actually is](#where-the-ceiling-actually-is). The shape held;
the figure came down a little, as a short run's figure usually does.

**One Tantivy index is not the constraint either.** A direct probe
(`crates/wagon-index/tests/write_concurrency.rs`, ten cores) feeding threads
straight into one `WagonIndex`:

| Feeder threads | Writer threads | docs/s |
|---:|---:|---:|
| 1 | 8 | 51,456 |
| 4 | 8 | 151,315 |
| 16 | 8 | 200,245 |
| 32 | 8 | 229,860 |
| 16 | 2 | **433,755** |
| 16 | 16 | 150,254 |

A single index absorbs 433,000 documents a second from sixteen threads on ten
cores. Tantivy's `IndexWriter::add_document` takes `&self` -- it stamps an
opstamp and sends on a channel -- so it was never the thing that needed one
writer at a time. Only `commit` does.

That second table is what decided the design. If one index can take that much,
then the parallelism does not need separate indices, and the read path -- search,
scoring, BM25 term statistics, aggregations, cursors, snapshots -- does not have
to change at all. There is still exactly one index to compute all of it from.

The first fix followed directly: `WagonIndex`'s writer moved from a `Mutex` to an
`RwLock`, with `add_document`, `delete_term` and `delete_query` taking the read
side and only `commit` taking the write side.

On its own it changed nothing: 34,569 against 34,205. Necessary, not sufficient,
because the engine's own lock above it was still there.

## Write streams

An index now has one or more **write streams**. A stream is one write-ahead log,
one writer and one apply gate. A write is routed to a stream by hashing its
document id.

That routing is the whole design in one sentence, and each half of it matters:

- **Hashed by id**, so a document's entire history lives in one stream. Two
  writes to the same document are therefore in one log, in order, and replay
  cannot invert them.
- **Streams do not wait on each other**, so writes to different documents no
  longer queue behind a single mutex.

All the streams feed one Tantivy index and one document store. Nothing on the
read path knows they exist.

The stream count is part of the on-disk layout: each stream keeps its own WAL
directory. Opening an index with a different count is refused, because the hash
would send a document to a log that does not hold its history -- part of its past
would replay and part would not, and the index would come up quietly wrong. The
error names the count to use instead.

One stream writes plain `wal/`, exactly as before, so the default layout is
unchanged byte for byte and an index written by an older build opens here.

```
wagond --write-streams 16
```

## The commit that multiplied

The first measurement of sixteen streams was **432 docs/s** -- eighty times
*worse* than one stream. The machine was 97% idle.

`/proc/diskstats` said what the CPU could not: 176 GB written to index 250,000
documents of 630 bytes. About 700 kB per document. That is not slowness, it is
write amplification, and it points at exactly one thing.

A Tantivy commit covers the whole index whichever writer calls it. Each writer
had its own clock and its own dirty flag, so sixteen writers on a one-second
cadence meant sixteen global commits a second, each re-sealing and re-merging
all the others' segments for an identical result. Roughly 1,900 commits over a
growing 100 MB index is 190 GB of rewriting -- which is what the disk counter
said.

The commit is now a group operation: one clock for the index, every gate held
across it so each writer's published offset still describes exactly the events
that commit included, and the index committed once. A group of one behaves as
before.

This is the part worth taking away. The lock fix was found by profiling, but the
commit storm was invisible to the profiler -- the process was idle, waiting on a
disk that was busy doing work nobody asked for. Different instrument, different
bug.

## The commit that was also an fsync

The section above made sixteen writers commit once instead of sixteen times.
This one is about what that one commit costs, and it is the first thing on
this page whose answer **depends on the operating system**. Read the second
half before you believe the first.

A Tantivy commit does two jobs. It seals the in-memory segments and
republishes `meta.json`, which is what makes documents findable, and it
`fdatasync`s every file it wrote and then the directory, which is what makes
them survive a power cut. Wagon needs the first once a second, per shard.
Lucene splits them -- `refresh` is visibility, `flush` is durability and is
rare -- which is why OpenSearch's indexing rate is flat across shard counts
(49,219 at 4, 51,172 at 8, 48,114 at 16) and Wagon's was not.

`wagon_index::Durability::OnDemand` takes the fsyncs out of the commit.
Measured as an A/B of one binary against itself, one flag apart, 600,000
documents in bulk requests of 2,000, seven interleaved repetitions, median:

| shards | `--index-sync every-commit` | `--index-sync on-demand` | |
|---:|---:|---:|---:|
| 4 | 105,069 | 112,950 | +7.5% |
| 8 | 88,306 | 105,349 | +19.3% |
| 16 | 83,148 | 104,712 | +25.9% |

The second column is the point, more than the third: it does not move with
the shard count. Taking the fsync out is what makes Wagon's indexing flat the
way OpenSearch's is, and the gap at sixteen shards was the fsync and not the
sealing.

**On a laptop.** Those figures are macOS on Apple silicon, where an fsync is
`F_FULLFSYNC` -- a full device cache flush, which is an honest durability
barrier and far more expensive than Linux's `fdatasync`, which returns once
the data is handed to a drive that may still be holding it in a volatile
cache. The same A/B on a Linux Xeon (Standard_D16s_v5, 16 vCPU, 62 GB,
kernel 6.8), same binary, same harness, same seven repetitions:

| shards | `every-commit` | `on-demand` | |
|---:|---:|---:|---:|
| 1 | 44,423 | 46,030 | +3.6% |
| 4 | 42,455 | 44,463 | +4.7% |
| 8 | 41,304 | 42,925 | +3.9% |
| 16 | 40,912 | 42,615 | +4.2% |

Four percent, and **flat** -- it does not grow with the shard count, which
is the whole claim. Put the two machines side by side and the fall from 4
shards to 16 decomposes cleanly:

| | macOS | Linux |
|---|---:|---:|
| fall, 4 -> 16, committing durably | -20.9% | -3.6% |
| fall, 4 -> 16, commit on demand | -7.3% | -4.2% |

The part the fsync accounts for is almost all of the macOS penalty and none
of the Linux one. What is left over is the same on both -- around seven
percent and four percent, within the noise of each other -- so there is a
second, smaller, platform-independent shard cost that this change does not
touch and that nothing on this page has yet explained.

Worth recording while looking: during a bulk load on that VM `wagond` used
**1.3 of 16 cores** and the client used 5%. Neither the disk nor the client
is the limit there, and the number is larger than anything in this section.
It is not a new mystery -- [Where the ceiling actually is](#where-the-ceiling-actually-is)
is the answer, and that harness loads one index. It is not fully accounted
for either: one index with sixteen write streams reached 3.9 cores on the
64-core machine and 1.3 on this one, and nobody has measured why those
differ.

Two things follow for anyone reading this to decide something.

The optimisation is **not** a durability trade, whatever its size. The fsync
inside a commit buys nothing Wagon relies on: a boot replaces the live index
directory from the newest snapshot, and with no snapshot the writer replays
the log from offset zero, so the directory is never the record of anything.
What the fsync did buy, accidentally, was that the directory was always
*openable*; `wagon_index::durability` is the interlock that replaces it, and
an index directory left unsynced is discarded at boot rather than handed to
a Tantivy that cannot read it.

And the default is `every-commit`, on four percent. Changing how a server
reaches the disk is not something to do for four percent, and the tables
above are the argument for turning it on deliberately on a machine where you
have measured it -- which, if you develop on a Mac, you probably should.

### The interlock, tested against a real power cut

The paragraph above claims the fsync buys nothing Wagon relies on. That is a
claim about recovery, and until now nothing had tested it against the thing
it is a claim about: every crash test in this repository kills the process
with `SIGKILL`, which leaves the page cache intact and so proves survival of
process death and nothing about power loss.

`scripts/power-loss-test.py` cuts the virtual power of a VM with
`az vm stop --skip-shutdown` -- no ACPI, no chance to flush. Run against a
node started with `--index-sync on-demand --wal-sync always` on the Linux
Xeon above:

| run | acknowledged | present afterwards |
|---|---:|---:|
| one cut | 1,500 | **1,500** |
| five consecutive cuts, every generation re-checked after each | 1,500 | **1,500** |

The interlock is visibly what did it, rather than the directory happening to
survive. Every boot after a cut logged the discard and rebuilt:

```
WARN  the index directory was left unsynced by a previous run;
      discarding it and rebuilding from the snapshot and the log
INFO  snapshot restored  offsets={"wal": 1408}
INFO  replayed log tails  replayed=92
INFO  recovery complete   snapshots_restored=1 discarded_unsynced=1 replayed=92
```

Those 92 documents existed nowhere but the write-ahead log at the moment the
power went. The index directory was deleted whole and they came back anyway,
which is the invariant the whole mechanism rests on.

**And the test can fail**, which is the part worth more than the two passes.
The same harness, same VM, same cut, against a node deliberately started
with `--wal-sync never`:

```
acknowledged: 1200    present after the power cut: 1116
84 acknowledged documents did not survive: d1116, d1117, d1118 ...
DURABILITY CLAIM IS FALSE
```

Eighty-four lost, and they are a contiguous tail -- precisely the end of the
log that had not been forced to the device when the power went. So the cut
really does destroy unsynced writes on this platform, the harness really
does notice, and the two clean runs above are evidence rather than a test
that cannot go red.

## The delete that came back

Recovery replays the streams one after another, not interleaved. A
`delete_by_query` recorded in a single stream's log therefore ran, on restart,
*before* the other streams had replayed the documents it was meant to delete --
and those documents came back.

The record for an operation that spans streams is now appended to every stream's
log, so it appears in each history at the point it happened.

The test for it fails without the fix with 175 of 200 deleted documents back
from the dead; the 25 that stayed gone are the ones that hashed to the single
stream that held the record. That ratio is the signature of the bug, and it is
why the test asserts on the set of surviving ids rather than on a count.

## The tombstone nobody needed

Every indexed document went through Tantivy's delete queue first, to replace
the version it might be overwriting. The queue belongs to the index and every
writer feeding it contends there. On a bulk load of new documents, where there
is never anything to replace, that is a per-document trip through a shared lock
for nothing: **78,874 docs/s against 67,646**, a sixth of the remaining cost.

The document store already answers the question -- its `put` returns the new
version, and version 1 means it had no record of the id -- so the check is free.

With one exception, caught by the test suite rather than by review. A Tantivy
index's segments are on disk whether or not a snapshot was taken, but the
document store's records are only in the snapshot. Reopen after a hard stop and
the index is *ahead* of the store, so a replayed write looks new to the store
for a document the index already holds, and the index keeps two copies that no
later write repairs. The store is trusted only once the log's tail has replayed
and the two are moving together.

## Where the ceiling actually is

Both of these are twenty million documents on the same machine, loaded the same
way, by the same build. Not two-second bursts: long enough that merging is in
the number.

| | docs/s | cores | wall clock |
|---|---:|---:|---:|
| one index, one write stream (where this started) | 34,205 | 1.7 | — |
| one index, sixteen write streams | **75,212** | 3.9 | 265.9s |
| sixteen separate indices | **268,380** | 18.5 | 74.5s |

The middle row is 2.2x the first, and every lock between them has been taken
apart to get it. The third row is 3.6x the middle one, and nothing was taken
apart at all -- it is the same code, run against more indices.

That is the answer, and it is an architectural one rather than a bug: **a
Tantivy index is the unit of write parallelism.** Everything above it can be
split -- the lock was, the log was, the commit was, the uncommitted-writes map
was -- and the index underneath still takes writes at its own pace. Sharding the
engine's locks harder cannot pass it, which is exactly what the five dead
hypotheses were each discovering in turn.

Two things follow.

The first is for anyone deciding whether the engine is fast enough. 268,380
docs/s is a billion documents in **62 minutes**. One index at 75,212 is the
same billion in three and a half hours. The hardware and the language are not
what separates those two figures; the number of indices is.

The second is the shape of the work left. To get one logical index to that
figure it has to become several physical ones, with term statistics summed
across them at query time so that scores do not change. Write routing is
already there and already has the right shape: a document's stream is chosen by
hashing its id, which is exactly the routing a shard needs. What is not there
is the read side -- fan-out and merge, global IDF, cursors and scrolls spanning
shards, and a snapshot per shard.

## In a container

The figures above come from the binary on the host. The same build in the
published image, sixteen write streams, one container, two million documents:

```
loading                74,303 docs/s   landed 2,000,000/2,000,000, failed 0
                       1.09 GiB resident, 125% CPU
queries                match_all 6ms   term 2ms   match 7ms   bool+range 10ms
                       terms aggregation 0ms
elasticsearch endpoint _search total 2,000,000; scroll id issued and walked
restart                2,000,000 documents, same as before
on disk                3,528 MB
```

The restart is the one worth keeping. It stops the container and starts it
again with no snapshot taken, so every one of the sixteen logs replays in full,
which is the path on which trusting the document store about what the index
holds would double every document. Two million in, two million out.

## Running it yourself

The concurrency probe, which needs no server:

```sh
cargo test --release -p wagon-index --test write_concurrency -- --ignored --nocapture
```

The correctness tests for streams -- restart replay, snapshot and restore,
ordering within a document, deletes across streams, and the layout guard:

```sh
cargo test -p wagon-api --test write_streams
```

Every run that produced a number on this page asserted the landed document
count before reporting a rate. An early version of the harness did not, and
reported three results from a server that had failed to bind to its port and
was answering from a previous run's data. A throughput number with no
correctness check beside it is not a measurement.
