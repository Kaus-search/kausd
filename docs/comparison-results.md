# Comparison results from other people's hardware

Every number in [comparison.md](comparison.md) comes from one laptop. That is
the weakest possible basis for a performance claim, and this page is where it
stops being the only basis.

**Nothing here yet.** [Issue #29](https://github.com/Kaus-search/kausd/issues/29)
is the call, and this page is where the answers land.

## How to add one

```bash
python3 scripts/compare-hardened.py ./kausd /tmp/out
```

Needs Docker and [k6](https://k6.io); builds nothing. It prints a block that
already carries your CPU, core count, RAM and version — paste it into a
[benchmark result issue](https://github.com/Kaus-search/kausd/issues/new?template=benchmark-result.md).

A cloud VM, a desktop, a Raspberry Pi: all useful. **A result that disagrees
with the published table is the most useful of all** — please post it rather
than assume you ran it wrong.

## The maintainer's machine, for comparison

So you know what you are disagreeing with. Apple M5, 10 cores, 24 GB, SSD,
kausd 1.3.0, 4 shards:

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 57,736 | 6,441 | 5.0 | 13.0 | 2565 |
| OpenSearch, secured | 42,441 | 4,581 | 6.8 | 20.3 | 2608 |
| Kaus, open | 42,572 | 9,483 | 3.4 | 8.3 | 551 |
| Kaus, secured | 41,627 | 9,027 | 3.7 | 8.9 | 509 |

Two things in that table are worth saying out loud, because a benchmark
published by the author of one of the engines should name what it loses:

- **OpenSearch indexes faster than Kaus with both left open**, 57,736 against
  42,572. That is not a rounding error and it is not hidden in a footnote.
- What changes is the *cost of securing it*. OpenSearch gives up about a
  quarter of its indexing throughput and a third of its query throughput when
  the security plugin goes on; Kaus gives up about two percent of each. The
  secured pair is the comparison that matters, because nobody runs a search
  cluster on an open port.

Memory is the other durable difference: about 2.5 GB against about 0.5 GB for
the same corpus.
