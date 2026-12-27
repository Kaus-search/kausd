# What has to be in memory, and what doesn't

The worry is a fair one and it is the right worry: nobody's index fits in
RAM. Here is what this engine actually keeps resident, measured rather than
assumed, and what you can do about the part that used to be unbounded.

## The inverted index was never in memory

It is memory-mapped. The posting lists, the term dictionary, the fast fields
and the stored documents all live in files, and the kernel pages in what gets
touched and evicts what doesn't. That is an LRU already, written by people who
do nothing else, with access to information no userspace cache has.

So a 500 GB index on a 16 GB machine is not a problem in itself. It is slower
than a 16 GB index, because more reads miss the page cache and go to the disk,
but it works, and nothing has to be sized to fit.

## Document bodies already spill

The document store keeps a body in memory until `compact_bodies()` moves it to
a file, after which the record holds an offset. Compaction runs on its own.

## What was unbounded, and what it cost

The record itself — the id, the version, the pointer to the body — stayed
resident for every document, forever. With every body already spilled:

```
  documents          : 300,000
  resident           : 37 MB
  per document       : 130 B
```

130 bytes a document does not sound like much until you multiply:

| documents | resident |
|---:|---:|
| 1 million | 124 MB |
| 100 million | 12.1 GB |
| 1 billion | 121 GB |

That is the limit the question was pointing at, and it was real.

## The cap

```rust
let mut store = MemDocStore::with_spill(&path)?;
store.set_capacity(Some(1_000_000));
```

Set, the store stops being the record of what exists and becomes a cache over
the index. Measured, with a cap of 50,000:

| documents written | records resident | resident |
|---:|---:|---:|
| 304,096 | 49,984 | 8 MB |
| 1,004,096 | 49,984 | 8 MB |
| 2,004,096 | 49,984 | 8 MB |

Flat. Reproduce it with:

```bash
cargo run --release -p wagon-docstore --example spillcost -- 2000000 /tmp/spill 50000
```

## The three things that make it safe, and the one that nearly didn't

**The version had to go into the index first.** It used to live only in the
document store. Evicting a record would have thrown it away, and a
compare-and-set against an evicted document could then only refuse or guess —
silent, occasional, data-losing wrongness. So documents now carry a hidden
`_kaus_version` column: eight bytes, on disk, stored and fast. Everything the
store holds about a document can be read back from the index, which is what
makes a record safe to drop. That column is the precondition for all of this
and it is tested on its own.

**A record written since the last commit is pinned.** This store exists so
that a write which has returned is visible to the next read, with no commit in
between — the index does not show a write until it commits. Evicting such a
record would turn an acknowledged write into a missing document. So eviction
skips them, and a store well over its cap because everything in it is
uncommitted is behaving correctly. The engine calls `committed_through` after
a commit to release them. Calling it before the commit is the bug this
interlock exists to prevent, and nothing in the store can detect it.

**Removing entries does not free memory.** This one nearly shipped wrong. A
`HashMap` keeps the buckets it grew to, so the first working version bounded
the record count to 49,984 and left resident memory at 43 MB of 58 — the cap
was being honoured and the memory was not. Shrinking the table once it is
mostly empty took it to 8 MB. The measurement is what caught it; the record
count alone looked fine.

## The bug the end-to-end test found

The store evicts correctly. The version round-trips through the index
correctly. Both have unit tests and both passed. The two were still wired
together wrongly, and only a test that went through the whole engine showed
it.

The **read** path was taught to rebuild an evicted record from the index. The
**write** path was not, and `put` derives a document's next version from what
the store currently holds. Against an evicted record that is nothing, so:

- a compare-and-set compared against version zero and refused — loud, visible,
  annoying;
- an ordinary write numbered the fourth version of a document as its first —
  **silent**, and every later compare-and-set against that document would then
  have been deciding on a fiction.

The second is the one that matters. Nothing would have reported it. The fix is
that a bounded store is given the record back from the index before it is
written to, and both cases now have tests — including the quiet one, which is
the test worth having.

Two other end-to-end cases are tested because they are the ones a cache over
an index gets wrong: a document that never existed must still be absent, and a
*deleted* document must not be resurrected by the miss path, since the index
still holds it until the segment merges.

## On a running server

```bash
wagond --data-dir ./data --doc-cache-entries 1000000
```

Two servers, the same 200,000-document corpus loaded into each over HTTP:

| | documents | RSS | `GET /mail/_doc/doc-0` |
|---|---:|---:|---|
| no cap | 200,000 | 172 MB | found |
| `--doc-cache-entries 20000` | 200,000 | 134 MB | found |

The first document written is long past the cap and still comes back whole,
which is the part that had to be true. The 38 MB is real but small, because
200,000 records is only about 26 MB and most of a server's resident set at
that size is other things. That is the point of the advice below: at this
scale the cap is not worth setting. It is worth setting where 130 bytes a
document has become gigabytes.

## The one a live server found, and a unit test could not

Search a capped index and the hits came back with no `_source` and no
highlights. The documents were right; their bodies were missing. Four separate
places read bodies out of the document store — `doc_get`, the write path,
`doc_mget`, and the two search paths — and the fallback had been added to one
of them. They all go through one function now.

Underneath that was something subtler. A document rebuilt from the index's
typed fields is **not** the document that was written:

```
  resident:  {"body": "message number 0 ..."}
  evicted:   {"body": ["message number 0 ..."]}
```

A field that *may* hold an array comes back as a one-element array when a
scalar went in — and every field in a mapping imported from OpenSearch may
hold an array, because OpenSearch never says which do. So `_source` changed
shape depending on whether a document happened to still be cached. No client
can be written against that; it is not a wrong answer so much as no answer.

The index therefore keeps the verbatim body, in a hidden stored-only
`_kaus_source` column, written only when the engine is configured to evict —
it is a second copy of every body and nothing else reads it. On 20,000
documents the two directories came out at 18 MB uncapped and 17 MB capped:
inside the noise, because what the index stores for a `text` field already
dominates. Expect it to matter more on a schema that stores little.

A document written before the column existed cannot be rebuilt faithfully, so
an evicted read refuses loudly and says to reindex. Turning a cap on for an
existing index therefore needs a reindex — said plainly here because it is the
kind of thing that is otherwise discovered in production.

## What a cap costs

**Snapshots skip the document store, and that is fine.** `persist` walks the
resident records, so with a cap set it would write a file that looks complete
and is not. It refuses. The snapshot path therefore does not call it: it asks
whether the store needs snapshotting and, for a cache, writes the index alone.
The index carries every document's body and version, so a restart rebuilds the
store from it lazily — verified on a running server and in a test.

That was nearly a serious bug. The first version had the snapshot path call
`persist` and propagate the refusal, which abandoned the whole snapshot — the
index included, *after* it had already been written. A server with a cap set
published no snapshots at all, and a memory setting had quietly become a
durability regression. Nothing in the unit tests could see it; it showed up as
one `ERROR` line in a real server's log, found by going to look.

**A miss costs a lookup.** A read for an evicted document goes to the index by
term on the id field, which is an index read rather than a hash lookup.

**It is off by default.** Every existing deployment keeps today's behaviour
exactly: everything resident, nothing evicted, snapshots as before.

## A budget in bytes, which is what you actually have

`--doc-cache-entries` bounds *records*. The memory that implies depends on how
large they are, which is a property of the data rather than of the machine
being sized -- and the gap is not small. A million 130-byte records is 130 MB;
a million 8 KB records is 8 GB. Someone setting the flag to fit a 16 GB box has
to know their mean document size, and has to re-derive it whenever the data
changes shape.

`--doc-cache-bytes` bounds the thing the box actually has:

```
wagond --data-dir ./data --doc-cache-bytes 2147483648   # 2 GiB per shard
```

Set both and whichever binds first wins, which is what setting both means: a
record count to bound the table, a byte budget to bound the bodies.

What it counts, precisely:

- **Bodies on the heap**, after compression. A body that compressed to 400
  bytes counts 400, not its original size.
- **Plus an estimate of per-record overhead**, currently 96 bytes: the record
  struct, the id and its `Arc` header, the touch counter, and the hash
  bucket. An estimate rather than a measurement, because a store cannot
  portably ask the allocator -- but a budget that ignored it would be wrong by
  the largest factor exactly where a record count is already worst, which is
  many small documents.
- **Not spilled bodies.** A spilled body is on disk; that is the point of
  spilling.

## Both caps are per index shard, which multiplies

This is the part that surprises people, and it is worth stating plainly
because the flag names do not say it.

The figure you give is **each shard's store**, not the index's total. A
sixteen-shard index with `--doc-cache-entries 1000000` will hold up to
**sixteen million** records, not one million. The same goes for
`--doc-cache-bytes`.

Within one shard's store the figure is then divided again across the 64 lock
shards, each getting its share. That division is internal and does not change
the total -- a store given a million holds about a million. It is only the
per-index-shard multiplication that changes what you get, and only that one
you need to do arithmetic for:

```
memory you are budgeting = --doc-cache-bytes x number of index shards
```

It works this way because each shard's store is independent, with its own
locks and its own eviction. A cap shared across shards would need coordination
on every write, which is the contention the sharding exists to avoid. The
honest trade is that the flag is per shard and you multiply.

## What it will not do

Three limits worth knowing before you plan around it:

- **Turning a cap on does not shrink an index that is already resident.** The
  store evicts on write, so a shard taking no writes stays as large as it was.
  Nothing walks the store to bring it down to a newly-lowered cap.
- **Nothing adapts.** The figure is the figure; the store does not grow into
  spare memory or back off under pressure. Sizing it is yours to do.
- **A miss costs an index lookup**, and that cost is smaller than it
  sounds. Measured below. `GET /v1/indices/{index}` reports
  `doc_store_hits` and `doc_store_misses` in its stats; both are monotonic
  since the process started, so take two readings and subtract.
- **The cap does not bind while you are loading.** Eviction runs on a
  write, and a record written since the last commit is pinned -- the index
  cannot answer for it yet, so dropping it would lose an acknowledged
  write. Bulk-load a corpus and commit once at the end, and *nothing is
  ever evictable while the writes are happening*: the store finishes
  holding every document, and the cap looks broken. It is not; it was never
  allowed to run. Commit as you load -- `?refresh=true` every batch, or a
  short `commit_interval_ms` -- and the store settles where you asked. This
  caught out the benchmark below before it caught out anyone else.

## What a miss actually costs

`scripts/bench-doc-cache.py`. Two nodes, same corpus, same reads; one
uncapped, one capped far below the corpus so that nearly every read misses.
That measures the floor -- the cost when the cache never helps -- rather
than a realistic hit rate.

The run reads back `doc_store_misses` from the server either side of each
measurement and prints the miss rate it actually achieved, because the
first version of this benchmark measured a capped node that had quietly
evicted nothing and reported a confident "a miss costs nothing".

20,000 documents of 8 KiB, 99.4% of reads missing, one laptop, loopback:

| concurrency | resident p50 | capped p50 | p99 ratio | throughput ratio |
|---|---|---|---|---|
| 1 | 0.173 ms | 0.174 ms | 1.01x | 1.01x |
| 4 | 0.547 ms | 0.521 ms | 0.95x | 0.95x |
| 8 | 1.104 ms | 1.113 ms | 1.02x | 1.02x |
| 32 | 4.510 ms | 4.539 ms | 0.98x | 1.01x |

**The difference is below the measurement floor**, and -- the part worth
having -- it stays flat from 1 to 32 concurrent readers. The worry that
justifies measuring this is that a miss turns every `get` into a search and
that the extra work collapses under load, taking the tail with it. It does
not: the ratio at 32 is the ratio at 1.

Shorter runs showed 1.04x and a longer one showed 1.00x, so treat anything
under about 5% here as noise rather than signal.

Why so cheap: rebuilding a record is a term lookup on the id field and a
stored-field fetch, not a query. Over HTTP that disappears into request
handling, which is most of the 0.17 ms.

What this does **not** establish: the corpus is small enough that the index
stays in page cache, so this is the cost of a miss that hits warm pages. A
corpus large enough to fault from disk on every rebuild is a different
measurement, and nobody has run it. Treat the table as evidence that the
cap is cheap at the scale where you would turn it on, not as a claim that a
miss is free at every scale.

## So what should you set it to

Leave it unset below a few tens of millions of documents: 130 bytes each is
not worth managing, and the engine is simpler with one less thing to be wrong
about.

Above that, prefer `--doc-cache-bytes`. Take the memory you are willing to
spend, divide by the number of shards in the index, and give that. Then watch
`doc_store_misses` and raise it if you are missing more than the next section
says you can afford.
