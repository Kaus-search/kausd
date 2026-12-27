# Wagon and OpenSearch, measured the same way

Both engines, the same corpus, the same queries, the same shard count, each
measured twice: wide open, and with everything a production deployment turns
on. Run it yourself with
[`scripts/compare-hardened.py`](../scripts/compare-hardened.py).

## The short version

At 16 shards, secured on both sides — which is the configuration anyone
actually runs:

| | Wagon | OpenSearch 2.17.1 | |
|---|---:|---:|---|
| Queries | **10,475/s** | 6,110/s | **1.7x** |
| p95 latency | **7.2 ms** | 16.3 ms | **2.3x better** |
| Memory | **472 MB** | 2,672 MB | **5.7x less** |
| Indexing | 42,556/s | **48,114/s** | 0.88x — OpenSearch wins |
| Cost of turning security on | −0% index, −5% query | −16% index, −11% query | |

Wagon answers queries faster with a much tighter tail, in a fifth of the
memory, and pays almost nothing for authentication. It indexes about 12%
slower at this shard count, for a reason described below that you can
configure away if indexing is what you care about.

**A second machine now disagrees with two of those five rows.** On an Azure
D16s_v5 (Intel Xeon 8573C, Linux) the query lead at 16 shards is 32% rather
than 1.7x, the memory lead is 13.6x rather than 5.7x, and indexing barely
falls with shard count at all. The numbers above are still what this
hardware produced; they are not what every machine produces. See
[comparison-results.md](comparison-results.md).

**Change the shard count and the result changes sides**, and no setting of
it wins everything:

| secured, both engines | 4 shards | 8 shards | 16 shards |
|---|---|---|---|
| Indexing | **Wagon +19%** | OpenSearch +16% | OpenSearch +13% |
| Queries | OpenSearch +6% | **Wagon +48%** | **Wagon +71%** |
| p50 | OpenSearch better | **Wagon better** | **Wagon better** |
| p95 | **Wagon better** | **Wagon better** | **Wagon better** |
| Memory | **Wagon 6.7x less** | **Wagon 6.6x less** | **Wagon 5.7x less** |

Wagon uses a fraction of the memory at every shard count and has the better
tail at every shard count. Everything else is a trade: shard more and Wagon
wins queries by a lot and loses indexing; shard less and it wins indexing
and loses queries by a little. The 4-shard query figure was measured three
times, because at 2% it looked like noise; it is not, and the later runs put
it at 4–8%.

## A correction to what this page used to say

This page previously claimed **2.5x OpenSearch's query throughput**. That
number came from a harness that gave Wagon 16 shards with a routing key and
gave OpenSearch **one shard and no routing**. Each Wagon query therefore
searched a sixteenth of the corpus and each OpenSearch query searched all of
it with a tenant filter. The engines were not doing the same work, so the
ratio measured the configuration as much as the engine.

Measured today, in the same conditions, the gap that configuration opened up
is visible directly:

| OpenSearch 2.17.1, open | queries |
|---|---:|
| 1 shard, unrouted — what the old harness measured | 4,725/s |
| 16 shards, routed — the same deployment Wagon was given | 6,850/s |

So the honest figure against a fairly configured OpenSearch is **1.7x, not
2.5x**. The direction of the old claim survives; its size did not. Reproduce
the old configuration with `--as-published` if you want to see this for
yourself rather than take it on trust.

The withdrawn claim is still in [CHANGELOG.md](../CHANGELOG.md) under 0.2,
where it was made, marked as superseded. Deleting it would hide that it was
ever published.

## How this was measured

200,000 documents over 16 tenants: an id, a tenant, a title, a body of a few
sentences, a timestamp, a status and a score. Indexing is bulk requests of
2,000 documents from a single client, measured end to end including the
write-ahead log sync. Queries are driven by [k6](../scripts/load.js), 40
virtual users for 15 seconds against a warm index, a mix of term, phrase,
range and aggregation queries with a routing key.

Both engines get **the same shard count** (16 by default; set
`WAGON_BENCH_SHARDS`) and **the same routing key**, because that is the only
way the ratio means anything.

Each is measured twice:

- **open** — no authentication, no TLS, no request limits, on either side.
- **secured** — Wagon with `--auth-file`, basic auth on every request, TLS,
  cost limits and a rate limit. OpenSearch with the security plugin enabled,
  its demo certificates, basic auth on every request, HTTPS.

Memory is resident set size at the end of the query phase: for OpenSearch the
container's total, for Wagon the process's. Both include whatever the engine
has cached, which is the number that decides what you have to pay for.

## The full table

16 shards on both sides, routed:

> Every number below comes from one laptop. [comparison-results.md](comparison-results.md) collects runs from other people's hardware, and a result that disagrees with this table is the most useful kind — see [#29](https://github.com/wagondb/wagondb/issues/29).

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 56,944 | 6,850 | 4.6 | 12.7 | 2,575 |
| OpenSearch, secured | 48,114 | 6,110 | 4.9 | 16.3 | 2,672 |
| Wagon, open | 42,539 | 11,013 | 3.1 | 6.1 | 462 |
| **Wagon, secured** | **42,556** | **10,475** | **3.2** | **7.2** | **472** |

4 shards on both sides, routed:

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 56,976 | 6,399 | 4.6 | 17.0 | 2,566 |
| OpenSearch, secured | 49,219 | 5,666 | 5.5 | 16.9 | 2,678 |
| Wagon, open | 58,979 | 5,707 | 5.7 | 14.4 | 381 |
| **Wagon, secured** | **58,597** | **5,546** | **6.0** | **14.7** | **359** |

8 shards on both sides, routed:

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 57,622 | 7,965 | 3.9 | 10.7 | 2,562 |
| OpenSearch, secured | 51,172 | 5,810 | 5.2 | 17.2 | 2,678 |
| Wagon, open | 46,412 | 9,318 | 3.6 | 7.7 | 476 |
| **Wagon, secured** | **43,935** | **8,596** | **3.8** | **9.3** | **405** |

The 4-shard configuration was run three times, because its 2% query gap was
small enough to be noise. The two later runs give Wagon 5,728 and 5,842
queries a second against OpenSearch's 6,220 and 6,088, so the gap is real
and somewhat larger than the first run suggested. Run-to-run spread on this
machine is a few per cent; treat any difference under about 5% as a tie.

## Reading it

### Sharding is a trade, and you pick the side

Going from 4 shards to 16 moves Wagon from 5,546 to 10,475 queries a second
and from 58,597 to 42,556 documents a second. Queries get faster because a
routed query searches one shard, so sixteen shards means a sixteenth of the
postings to walk.

Writes get slower, and **not** for the reason this page used to give. It
said each shard syncs its own write-ahead log, sixteen fsyncs where there
was one. That is wrong: the shards of an index on a node share a log per
write stream, and a batch is grouped by stream, so one bulk request costs
one fsync whatever the shard count. [docs/throughput.md](throughput.md) had
already measured this and said "not the fsync"; this page contradicted it.

The real cost is the commit. Wagon makes documents searchable by committing
the shard's Tantivy index, and a Tantivy commit is durable — it finalises
segments and fsyncs them. Sixteen shards at a one-second commit interval is
sixteen durable commits a second. OpenSearch splits the two jobs: a Lucene
*refresh* makes documents visible without an fsync, and a *flush* makes them
durable, rarely. Its per-second per-shard cost is therefore much smaller,
which is why its indexing is flat across shard counts (49,219 at 4, 51,172
at 8, 48,114 at 16) and Wagon's falls.

Three things were measured to establish this, two of which were wrong:

- **Handing every shard's writer every event.** The shards share a log, so
  each writer had to be walked past records that were not its own — a mutex
  per shard per document. Fixed, by giving the event to its owner and
  telling the rest where the log reached once per batch. Worth about 1.5%.
- **Simultaneous fsyncs.** Every shard's committer woke on the same tick.
  Spreading them across the interval changed throughput by nothing
  measurable, so the change was reverted rather than kept.
- **The commit itself.** Raising the commit interval from 1s to 60s at
  sixteen shards recovers +21%, almost exactly the gap. This is the cause —
  *on this machine*. Specifically it is the fsync inside the commit, which
  the A/B below separates out, and that part of it is macOS's `F_FULLFSYNC`
  and does not reproduce on Linux.

Closing it means separating "visible" from "durable" in the index layer, as
Lucene does. **That is now possible and is not switched on here.**
`--index-sync on-demand` takes the fsync out of the commit, and measured as
an A/B of one binary against itself it is worth +7.5% at 4 shards, +19.3% at
8 and +25.9% at 16 — so Wagon's indexing stops moving with the shard count,
which is the shape of the gap rather than only its size.

Two reasons the table above was measured without it, and both are about
honesty rather than caution.

The first is that **the effect is mostly not there on Linux**. The figures
on this page are macOS on Apple silicon, where an fsync is `F_FULLFSYNC`, a
full device cache flush. Run the same A/B on a Linux Xeon
(Standard_D16s_v5, kernel 6.8) and it is worth +3.6% at one shard, +4.7% at
four, +3.9% at eight and +4.2% at sixteen -- four percent, and flat. The
fall from 4 shards to 16 is -20.9% here and -3.6% there when committing
durably, and -7.3% here and -4.2% there when not, so the fsync accounts for
nearly all of the macOS penalty and none of the Linux one, and both
platforms are left with the same unexplained few percent. On that VM Wagon's
bulk-index path uses 1.3 of 16 cores while the client uses 5%, so something
serial binds long before the disk does. The gap this section explains is
largely a property of the laptop it was measured on, which is exactly what
the note at the top of the table warns about.

The second is that an unsynced commit can leave an index directory that
Tantivy cannot open at all, so the fsync had to be replaced by an interlock
rather than deleted: a marker file, and a boot that discards the directory
and rebuilds it from the snapshot and the log. `crash_recovery.rs` writes
that torn state by hand and checks that every acknowledged write comes back,
and without the interlock the server does not start. That is still not a
power cut — SIGKILL leaves the page cache intact — and
`scripts/power-loss-test.py` has not been pointed at it.

If your load is read-heavy, shard more. If it is write-heavy, shard less, or
raise `commit_interval_ms` and accept that documents take longer to become
searchable — at sixteen shards that is worth more than any other dial. There
is no setting that wins both.

### The tail is the clearest win

p95 of 7.2 ms against 16.3 ms, and the gap widens with security on:
OpenSearch's p95 went from 12.7 to 16.3 ms when its security plugin was
enabled, while Wagon's went from 6.1 to 7.2. Garbage collection is most of
that difference. Wagon has no collector to pause it, which shows up in the
tail long before it shows up in the mean.

### Memory is the largest difference and the least interesting

472 MB against 2,672 MB is not a clever result; it is Rust against the JVM
with a heap sized for a production default. It matters because it is what you
pay for every month, and because it is what lets a Wagon node fit where an
OpenSearch node does not. It is not evidence of a better engine.

### Security costs Wagon almost nothing

Turning on authentication, TLS and request limits cost Wagon 0% of its
indexing and 5% of its queries. The same change cost OpenSearch 16% and 11%.
Argon2id is slow by design, so a verified password is cached for 60 seconds
and the slow path is reached once per client per minute rather than once per
request. The limits are checked before a request is allocated for, which is
cheap.

This is worth knowing because it means the open-and-insecure numbers people
usually quote are the ones you can nearly have. With OpenSearch, the
configuration you benchmark is not the configuration you run.

## What this does not measure

- **Replication.** Wagon was measured with one copy of each shard and so was
  OpenSearch. A second copy costs Wagon a synchronous round trip per write.
  Comparing them fairly needs two machines, which this harness does not have.
- **Recovery.** Neither engine was killed mid-write and restarted here.
  [docs/design-decisions.md](design-decisions.md) covers what Wagon promises
  and why.
- **Scale.** 200,000 documents fit in page cache on both sides. This measures
  the engines, not what either does when the index exceeds memory — where
  OpenSearch's many years of work on exactly that problem would likely tell.
- **Query breadth.** The mix is seven query shapes. OpenSearch answers a great
  many more; see [docs/opensearch.md](opensearch.md) for what Wagon does not.
- **Vector search.** The corpus here has no `dense_vector` field, so no row in
  the table involves one, and nothing here was run against OpenSearch's k-NN
  plugin. Wagon's own vector numbers — recall of the approximate path against
  the exhaustive one, beside the latency, which is the comparison that
  matters for an ANN index — are in
  [docs/vector-search.md](vector-search.md). They are measured against Wagon's
  exhaustive search, not against another engine.
- **A cluster under failure.** One node, both engines.

Every one of these is a place where OpenSearch may well be ahead. The
benchmark measures what it measures.
