# Kaus and OpenSearch, measured the same way

Both engines, the same corpus, the same queries, the same shard count, each
measured twice: wide open, and with everything a production deployment turns
on. Run it yourself with
[`scripts/compare-hardened.py`](../scripts/compare-hardened.py).

## The short version

At 16 shards, secured on both sides — which is the configuration anyone
actually runs:

| | Kaus | OpenSearch 2.17.1 | |
|---|---:|---:|---|
| Queries | **10,475/s** | 6,110/s | **1.7x** |
| p95 latency | **7.2 ms** | 16.3 ms | **2.3x better** |
| Memory | **472 MB** | 2,672 MB | **5.7x less** |
| Indexing | 42,556/s | **48,114/s** | 0.88x — OpenSearch wins |
| Cost of turning security on | −0% index, −5% query | −16% index, −11% query | |

Kaus answers queries faster with a much tighter tail, in a fifth of the
memory, and pays almost nothing for authentication. It indexes about 12%
slower at this shard count, for a reason described below that you can
configure away if indexing is what you care about.

**Change the shard count and the result changes sides.** At 4 shards Kaus
indexes 19% *faster* than OpenSearch and queries 2% slower — the same two
engines, the same corpus, a different trade. The shard count is the dial;
the table above is one setting of it, not a verdict.

## A correction to what this page used to say

This page previously claimed **2.5x OpenSearch's query throughput**. That
number came from a harness that gave Kaus 16 shards with a routing key and
gave OpenSearch **one shard and no routing**. Each Kaus query therefore
searched a sixteenth of the corpus and each OpenSearch query searched all of
it with a tenant filter. The engines were not doing the same work, so the
ratio measured the configuration as much as the engine.

Measured today, in the same conditions, the gap that configuration opened up
is visible directly:

| OpenSearch 2.17.1, open | queries |
|---|---:|
| 1 shard, unrouted — what the old harness measured | 4,725/s |
| 16 shards, routed — the same deployment Kaus was given | 6,850/s |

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
`KAUS_BENCH_SHARDS`) and **the same routing key**, because that is the only
way the ratio means anything.

Each is measured twice:

- **open** — no authentication, no TLS, no request limits, on either side.
- **secured** — Kaus with `--auth-file`, basic auth on every request, TLS,
  cost limits and a rate limit. OpenSearch with the security plugin enabled,
  its demo certificates, basic auth on every request, HTTPS.

Memory is resident set size at the end of the query phase: for OpenSearch the
container's total, for Kaus the process's. Both include whatever the engine
has cached, which is the number that decides what you have to pay for.

## The full table

16 shards on both sides, routed:

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 56,944 | 6,850 | 4.6 | 12.7 | 2,575 |
| OpenSearch, secured | 48,114 | 6,110 | 4.9 | 16.3 | 2,672 |
| Kaus, open | 42,539 | 11,013 | 3.1 | 6.1 | 462 |
| **Kaus, secured** | **42,556** | **10,475** | **3.2** | **7.2** | **472** |

4 shards on both sides, routed:

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 56,976 | 6,399 | 4.6 | 17.0 | 2,566 |
| OpenSearch, secured | 49,219 | 5,666 | 5.5 | 16.9 | 2,678 |
| Kaus, open | 58,979 | 5,707 | 5.7 | 14.4 | 381 |
| **Kaus, secured** | **58,597** | **5,546** | **6.0** | **14.7** | **359** |

## Reading it

### Sharding is a trade, and you pick the side

Going from 4 shards to 16 moves Kaus from 5,546 to 10,475 queries a second
and from 58,597 to 42,556 documents a second. Queries get faster because a
routed query searches one shard, so sixteen shards means a sixteenth of the
postings to walk. Writes get slower because each shard syncs its own
write-ahead log, and sixteen fsyncs where there was one is sixteen times the
fixed cost — the documents are spread over the same number of disk flushes,
each now mostly latency. [docs/throughput.md](throughput.md) traces where
that goes.

OpenSearch barely moves on indexing between the two (48,114 and 49,219)
because its shards share a translog flush. It gains less on queries than Kaus
does from the extra shards, which is why the lines cross.

If your load is read-heavy, shard more. If it is write-heavy, shard less, or
set `--wal-sync interval` and accept a bounded window of writes that an
abrupt power loss would lose. There is no setting that wins both.

### The tail is the clearest win

p95 of 7.2 ms against 16.3 ms, and the gap widens with security on:
OpenSearch's p95 went from 12.7 to 16.3 ms when its security plugin was
enabled, while Kaus's went from 6.1 to 7.2. Garbage collection is most of
that difference. Kaus has no collector to pause it, which shows up in the
tail long before it shows up in the mean.

### Memory is the largest difference and the least interesting

472 MB against 2,672 MB is not a clever result; it is Rust against the JVM
with a heap sized for a production default. It matters because it is what you
pay for every month, and because it is what lets a Kaus node fit where an
OpenSearch node does not. It is not evidence of a better engine.

### Security costs Kaus almost nothing

Turning on authentication, TLS and request limits cost Kaus 0% of its
indexing and 5% of its queries. The same change cost OpenSearch 16% and 11%.
Argon2id is slow by design, so a verified password is cached for 60 seconds
and the slow path is reached once per client per minute rather than once per
request. The limits are checked before a request is allocated for, which is
cheap.

This is worth knowing because it means the open-and-insecure numbers people
usually quote are the ones you can nearly have. With OpenSearch, the
configuration you benchmark is not the configuration you run.

## What this does not measure

- **Replication.** Kaus was measured with one copy of each shard and so was
  OpenSearch. A second copy costs Kaus a synchronous round trip per write.
  Comparing them fairly needs two machines, which this harness does not have.
- **Recovery.** Neither engine was killed mid-write and restarted here.
  [docs/design-decisions.md](design-decisions.md) covers what Kaus promises
  and why.
- **Scale.** 200,000 documents fit in page cache on both sides. This measures
  the engines, not what either does when the index exceeds memory — where
  OpenSearch's many years of work on exactly that problem would likely tell.
- **Query breadth.** The mix is seven query shapes. OpenSearch answers a great
  many more; see [docs/opensearch.md](opensearch.md) for what Kaus does not.
- **A cluster under failure.** One node, both engines.

Every one of these is a place where OpenSearch may well be ahead. The
benchmark measures what it measures.
