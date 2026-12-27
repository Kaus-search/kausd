# Comparison results from other people's hardware

Every number in [comparison.md](comparison.md) comes from one laptop. That is
the weakest possible basis for a performance claim, and this page is where it
stops being the only basis.

[Issue #29](https://github.com/wagondb/wagondb/issues/29) is the call, and
this page is where the answers land.

**The first answer disagrees with the published table in three places.** See
[Azure D16s_v5](#azure-d16s_v5-intel-xeon-8573c-16-vcpu-62-gb) below.

## How to add one

```bash
python3 scripts/compare-hardened.py ./wagond /tmp/out
```

Needs Docker and [k6](https://k6.io); builds nothing. It prints a block that
already carries your CPU, core count, RAM and version — paste it into a
[benchmark result issue](https://github.com/wagondb/wagondb/issues/new?template=benchmark-result.md).

A cloud VM, a desktop, a Raspberry Pi: all useful. **A result that disagrees
with the published table is the most useful of all** — please post it rather
than assume you ran it wrong.

## The maintainer's machine, for comparison

So you know what you are disagreeing with. Apple M5, 10 cores, 24 GB, SSD,
wagond 1.3.0, 4 shards:

| | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 57,736 | 6,441 | 5.0 | 13.0 | 2565 |
| OpenSearch, secured | 42,441 | 4,581 | 6.8 | 20.3 | 2608 |
| Wagon, open | 42,572 | 9,483 | 3.4 | 8.3 | 551 |
| Wagon, secured | 41,627 | 9,027 | 3.7 | 8.9 | 509 |

Two things in that table are worth saying out loud, because a benchmark
published by the author of one of the engines should name what it loses:

- **OpenSearch indexes faster than Wagon with both left open**, 57,736 against
  42,572. That is not a rounding error and it is not hidden in a footnote.
- What changes is the *cost of securing it*. OpenSearch gives up about a
  quarter of its indexing throughput and a third of its query throughput when
  the security plugin goes on; Wagon gives up about two percent of each. The
  secured pair is the comparison that matters, because nobody runs a search
  cluster on an open port.

Memory is the other durable difference: about 2.5 GB against about 0.5 GB for
the same corpus.

## Azure D16s_v5, Intel Xeon 8573C, 16 vCPU, 62 GB

The first run from hardware that is not the maintainer's laptop, and it
contradicts the published table in three places. All four engine
configurations, at 4, 8 and 16 shards, same corpus and same queries.

- **CPU** Intel Xeon Platinum 8573C (Emerald Rapids), 16 vCPU
- **RAM** 62 GB
- **Disk** Azure Premium SSD v2, 20,000 provisioned IOPS, 800 MB/s
- **OS** Linux 6.8.0-1077-azure, Ubuntu 22.04
- **Version** wagond 1.6.7 (`2e62d9c`), OpenSearch 2.17.1

### What disagrees

**Wagon's query lead is much smaller here, and at 4 shards it reverses.**
The laptop table reports Wagon ahead by 48% at 8 shards and 71% at 16. On
this machine it is 20% and 32% — real, but less than half the published
figure. At 4 shards OpenSearch wins outright, 4,789 queries a second
against 4,166, where the laptop had Wagon ahead by roughly half again.

**The memory difference is larger than published, not smaller.** The
headline says 5.7x. Here it is 13.6x: 211 MB against 2,865 MB at 16 shards.
This is the most consistent result on the page and the one least sensitive
to hardware.

**Indexing does not fall as shard count rises.** This is the important one,
because that fall is the whole premise of
[#33](https://github.com/wagondb/wagondb/issues/33):

| Wagon indexing | 4 shards | 16 shards | change |
|---|---:|---:|---:|
| laptop, macOS, Apple M5 | 58,597/s | 42,556/s | **−27.4%** |
| this machine, Linux, Xeon, secured | 28,812/s | 27,183/s | **−5.7%** |
| this machine, Linux, Xeon, open | 29,464/s | 28,657/s | **−2.7%** |

Sixteen durable commits a second cost this machine almost nothing and cost
the laptop a quarter of its indexing throughput. The obvious suspect is
`F_FULLFSYNC`, which macOS makes far more expensive than `fdatasync` is on
Linux — but that is a hypothesis, not a measurement, and nobody has isolated
it yet. What is measured is that **the gap #33 proposes to close is mostly
not there on this hardware.**

### What holds

**The cost of turning security on**, which is the claim the comparison was
rewritten around. Wagon gives up 3.0%, 4.5% and 7.5% of its query throughput
at 4, 8 and 16 shards; OpenSearch gives up 15.5%, 20.9% and 17.8%. The
ratio is smaller than the laptop's — Wagon's own cost grows with shard count
here, which the laptop did not show — but the shape is the same and it is
the claim that survives the change of hardware best.

**The tail.** Wagon's p95 is better at 8 and 16 shards — 9.9 ms against
14.5 ms at 16 — which matches what the laptop found.

### The full table

| 4 shards | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 26,684 | 5,667 | 5.8 | 14.2 | 2,805 |
| OpenSearch, secured | 23,676 | 4,789 | 6.9 | 16.8 | 2,913 |
| Wagon, open | 29,464 | 4,294 | 8.3 | 17.0 | 161 |
| **Wagon, secured** | **28,812** | **4,166** | **8.6** | **17.4** | **161** |

| 8 shards | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 29,169 | 6,804 | 4.7 | 12.0 | 2,847 |
| OpenSearch, secured | 25,288 | 5,380 | 6.1 | 15.0 | 2,882 |
| Wagon, open | 28,843 | 6,767 | 5.1 | 10.8 | 184 |
| **Wagon, secured** | **28,094** | **6,461** | **5.4** | **11.3** | **181** |

| 16 shards | index/s | query/s | p50 ms | p95 ms | memory MB |
|---|---:|---:|---:|---:|---:|
| OpenSearch, open | 30,721 | 6,766 | 4.5 | 14.4 | 2,892 |
| OpenSearch, secured | 25,643 | 5,559 | 5.8 | 14.5 | 2,865 |
| Wagon, open | 28,657 | 7,903 | 4.4 | 9.2 | 206 |
| **Wagon, secured** | **27,183** | **7,313** | **4.7** | **9.9** | **211** |

### The disk, and why there are two runs

The run was done twice, because the first one was not measuring the engines.

On the VM's default OS disk — an Azure P10, 500 provisioned IOPS — both
engines sat between 23,589 and 30,586 documents a second at every shard
count. Two unrelated engines converging on one number regardless of
configuration is the signature of a bottleneck that belongs to neither, so
the run was repeated on a Premium SSD v2 with 20,000 IOPS. `fio`, 4 KiB
random write, four jobs, measured 1,003 IOPS on the OS disk against 5,663
on the v2 at the same queue depth.

Indexing rose by about 8%. **So the disk was not the ceiling either** — at
these rates the harness and the engines are CPU-bound on this machine, and
the ~28,000/s figure is what sixteen Xeon vCPUs do with this corpus, not
what the storage allows. Both tables are reported above rather than only the
faster one, because the first is what a reader who provisions a default
cloud VM will actually get.

One detail that would have invalidated the comparison if it had been missed:
`compare-hardened.py` starts OpenSearch in Docker **with no volume mount**,
so OpenSearch's data lives under Docker's data root while Wagon writes to the
work directory it is given. Moving Wagon to the fast disk and leaving Docker
on the slow one would have produced a large, entirely artificial Wagon win.
Docker's `data-root` was moved to the same volume before the second run.
