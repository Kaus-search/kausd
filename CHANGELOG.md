# Changelog

Versions are about what the engine can be trusted to do, not how much was
written. Each entry says what changed, what it costs, and what is still not
there — the last of those being the part a version number alone never tells
you.

## 0.2.0 — local sharding, routed

An index can be split into several Tantivy indices under one name, with a
document placed by hashing its routing key. One machine, one process: this
buys write and query throughput, not capacity. Sharding across machines is
[1.0](#planned).

### Added

- **`shards` and `routing_field` in the index schema.** `shards: 1`, the
  default, is the unsharded engine byte for byte — same directory, same name,
  nothing routes or merges. Both are part of the on-disk layout rather than
  tuning: changing either means reindexing, because they decide where every
  document lives.
- **`?routing=` on search**, as in Elasticsearch, sending a query to the one
  shard that can hold its answers. A routed search is a single-index search:
  it costs what the unsharded engine costs and does everything the unsharded
  engine does.
- **Global IDF across shards.** A fanned-out search gives every shard the
  summed collection statistics of all of them, so a term is weighed against
  the whole corpus. Without it, scores from different shards are computed on
  different scales and merging them orders the results wrongly.
- **`number_of_shards` honoured** when translating an OpenSearch create-index
  body, in both the flat and nested spellings, as a string or a number.

### Measured

Two measurements, and they say different things because they ask different
questions.

**In process**, against 200,000 documents with every core busy
(`crates/kaus-index/tests/routing_vs_filter.rs`):

| | queries/s | |
|---|---:|---:|
| one index, narrowed by a tenant filter | 5,777 | — |
| 16 shards, routed | 125,917 | **21.8x** |

Both return an identical set of documents, which the test asserts before it
reports a timing. The difference is mechanism: a filtered query walks the text
query's postings across the whole corpus and discards fifteen sixteenths of
what it finds; a routed query never has those documents to discard.

**Over HTTP**, the same corpus through the server
([docs/comparison.md](docs/comparison.md)):

| | index/s | query/s | p95 ms | memory MB |
|---|---:|---:|---:|---:|
| Kaus 0.1 | 62,286 | 3,887 | 22.1 | 335 |
| Kaus 0.2, unsharded | 62,409 | 3,807 | 23.6 | 381 |
| Kaus 0.2, 16 shards routed | 42,419 | 11,209 | 5.9 | 477 |
| OpenSearch 2.17.1 | 45,058 | 4,421 | 17.5 | 2,559 |

Twenty-two times in process becomes **2.5x** through the server, because a
request carries HTTP and JSON that routing does not make cheaper. The
in-process figure is the search getting faster; the HTTP figure is what a
caller sees, and it is the one to plan with.

Three things to take from the second table. 0.2 did not cost 0.1 anything:
unsharded, the two are the same engine. Routed sharding is worth **2.5x
OpenSearch's query throughput at a fifth of the memory**, and its p95 is
better by more than its average is.

And it indexes **within 6% of OpenSearch** -- 42,419 documents a second
against 45,058 -- while still giving up 32% against unsharded Kaus. That
last figure was 11,774 when sharding first landed, a fifth of unsharded, and
getting it here took two fixes: dividing the `--writer-threads` budget
between the shards instead of giving each the whole of it, and giving an
index one write log for all its shards instead of one each. What remains is
sixteen index commits a second against one; with commits out of the way
sixteen shards match one. So sharding is now a question of whether routing
suits the workload, rather than a write-throughput cliff to think twice
about.

### Not supported on a scattered search

Aggregations, collapse, an explicit sort and cursors refuse with an error that
says to pass `routing`. None can be merged correctly from each shard's
finished results — an average has lost its count, terms buckets have lost the
tail each shard trimmed, a collapse can return one group twice, a cursor
describes a position in one reader. Each could be made to return a plausible
number instead, and a plausible wrong number is the worst outcome available
here, because nothing downstream can tell it is wrong. All of them work on a
routed search.

### Also

- The feature inventory no longer claims Kaus has no replication and no
  backup. Both ship, both have CI jobs against a real Redpanda and a real S3
  server; two empty placeholder modules left beside the real ones had made the
  stale text look true.

## 0.1.0

The single-machine engine: one index, one copy, one binary. Write streams,
scroll, counters that re-rank without a reindex, exact aggregations,
replication over a shared log, snapshots to object storage, and an
Elasticsearch-compatible API. Measured against OpenSearch throughout — see
[docs/benchmarks.md](docs/benchmarks.md) and [docs/sizing.md](docs/sizing.md).

## Planned

**1.0 — sharding across machines.** What 0.2 does in one process, across
several: cluster membership, a coordinator, rebalancing, and a query path that
answers when a shard is unreachable. The measurements in
[docs/sharding.md](docs/sharding.md) are the reason this is a separate version
rather than a flag — distribution costs what it costs, and the honest claim
for it is capacity, not speed.
