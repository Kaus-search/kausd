# FAQ

Short answers. Longer ones in [FEATURES.md](../FEATURES.md) and
[COMPARISON.md](../COMPARISON.md).

---

### Why not just use OpenSearch?

Usually you should. OpenSearch is mature, distributed, has a vastly larger feature
set and an ecosystem around it, and you can buy it as a managed service.

The one thing it does not do well is the thing Kaus exists for: **a counter update
rewrites the whole document through the indexing pipeline.** If your ranking
depends on likes, views and shares that change thousands of times a minute, you are
reindexing constantly to move a number. Kaus keeps those numbers in a separate
store, mutates them in place, and reads them inside the scoring loop, so a like
never touches the inverted index (`crates/kaus-ingest/src/writer.rs`).

The second thing is ranking: in OpenSearch an arbitrary scoring formula is a
Painless script or a plugin; in Kaus it is an expression you register under a name
and change without a deploy.

If neither of those is your problem, use OpenSearch.

---

### Why not Vespa?

Vespa does everything Kaus does and more, at far greater scale, and has done for a
decade. In-place attribute updates without reindexing, a ranking framework that is
strictly more expressive than Kaus's expression language, grouping and aggregation
that is more general than Kaus's collapse, native vector search, and all of it
across a real distributed cluster.

**If you need what Vespa does at Vespa's scale, use Vespa.** That is not a polite
hedge; it is the correct answer for most people who find this project.

Kaus exists for the band below that: a dataset that fits on one machine, where a
Vespa cluster is mostly adoption and operational cost. The trade you are making is
a much smaller system you can read end to end, against a much smaller feature set
and no distributed story at all.

---

### Why no sharding?

Because the dataset fits on one machine, and sharding is what you build when it
does not.

Sharding costs a routing layer, cluster membership and consensus, rebalancing,
cross-shard query merging, and per-shard statistics that make scoring depend on
where a document happened to land. Dropping it buys a single writer per index (so
no code path needs retry-on-conflict), interchangeable replicas, and global IDF.
The decision and its consequences are written down in
[docs/adr/0001-single-machine-full-copy.md](adr/0001-single-machine-full-copy.md).

The honest cost: **the dataset must fit on one machine**, and write throughput is
bounded by one writer per index — you cannot raise it by adding nodes. If either
of those is a problem, Kaus is the wrong engine and no configuration change will
fix it.

---

### Is it production-ready?

**No.** Not for anything whose loss or exposure would matter.

What is missing, specifically:

- **No authentication, no authorization, no TLS.** Every endpoint, including
  `DELETE /v1/indices/{index}`, is open to anything that can reach the port
  (`SECURITY.md`).
- **No multi-replica mode.** The shared ordered log does not exist, so one replica
  is the only correct configuration — a single point of failure with a
  restart-time RTO and a snapshot-interval RPO.
- **No snapshots to object storage.** If the volume is lost, there is nothing to
  recover from.
- **No query cost limits.** An expensive-but-valid query is bounded only by its
  deadline, after the memory has been allocated.
- **No rate limiting.**
- **No published benchmarks.** See [benchmarks.md](benchmarks.md); until a number
  appears there, every performance statement about Kaus is design intent.
- **No differential testing against another engine.** `crates/kaus-parity` prints
  `kaus-parity: not wired yet` and does nothing else.
- **The operator has no leader election, no metrics, no probes and does not apply
  `spec.indices`** (`operator/README.md`).

What *is* solid: the write path and recovery are carefully built and tested —
CRC-checked segmented WAL with torn-tail truncation, an offset fence that makes
replay exactly-once over non-idempotent operations, and snapshots that freeze all
three stores with the log offset together. The query and collection layers handle
the cross-segment cases that are easy to get subtly wrong. That is a good
foundation, not a production system.

Run it where you would run any v0.1: behind your own gateway, on a trusted
network, with a restore drill you have actually performed.

---

### How does ranking work?

Three layers, and you can use any combination.

1. **BM25**, from Tantivy, as the base score. IDF is global — see the next answer.
2. **An expression**, via `script_score`, which wraps an inner query and computes a
   score per document from fast fields, counters, request parameters, the inner
   BM25 score and a `now()` fixed for the whole request. `mode` says how the two
   combine: `replace` (default), `multiply`, `sum`, `min`, `max`.
3. **Sort keys**, which override score ordering entirely. `_score`, any declared
   `fast` field, or `_expr` with an expression source.

A feed ranking looks like this:

```
(1.0 + saturation(counter("likes"), 50.0) * 2.0
     + saturation(counter("comments"), 10.0) * 3.0)
  * exp(-0.0000000058 * (now() - field("created_at")))
  * (contains(param("followed_author_ids"), field("author_id")) ? 1.6 : 1.0)
```

The expression is compiled once per query and evaluated per candidate document.
Register it as a named template with `PUT /v1/q/home_feed` and clients call
`GET /v1/q/home_feed?user_id=42` — ranking changes then ship by re-registering the
template, not by releasing every client.

Three things to know before you write one:

- **A field must be declared `fast: true`** to be readable from an expression. A
  non-fast field reads as `null` **silently** — it is not an error, and null
  arithmetic collapses the score to 0.0.
- **Null semantics are fixed and documented**, and some of them will surprise you:
  `null == null` is true, but any ordered comparison involving null is false. The
  full table is in [FEATURES.md](../FEATURES.md#the-expression-language) and every
  row has its own test.
- **You cannot sort directly on a counter name.** Sort keys must be `_score`,
  `_expr`, or a declared fast *field*; counters are not fields. Use
  `{"field": "_expr", "expr": "counter(\"likes\")", "desc": true}`.

---

### Why is my BM25 score different from OpenSearch?

Because **Kaus computes IDF globally over one full copy, and a sharded engine
computes it per shard.** In OpenSearch a term's inverse document frequency is
derived from the documents in the shard that answered, so the same document can
score differently depending on where it landed. Kaus has one copy of everything, so
there is one IDF.

Rank order between the two is close. **Absolute scores are not.**

The practical consequence: anything that tiers results by absolute score — a
`min_score` cutoff, a relevance threshold in a client, `if (score > 4.2)` — needs
re-tuning against Kaus's own distribution. Logic that uses only rank order is
unaffected.

This is a design consequence, not a bug, and it is the first thing to check when a
migrated query looks wrong. See
[COMPARISON.md](../COMPARISON.md#migrating-from-opensearch) and
[docs/adr/0001-single-machine-full-copy.md](adr/0001-single-machine-full-copy.md).

Two smaller sources of difference: `filter` clauses in Kaus score **exactly zero**
(they are wrapped in a zero-boost constant-score query), and `script_filter`
matches score **0.0** rather than the inner query's score.

---

### Can I run more than one replica?

**No.** Not correctly, in v0.1.

Replication in `SPEC.md` works by every replica independently replaying one shared
ordered log. That log is a Kafka or Redpanda partition, and **the Kafka source is
not written.** `EventSource` has two implementations — the local write-ahead log
and a test vector (`crates/kaus-ingest/src/source.rs`). The Kafka module is an
empty `pub mod kafka {}` with a doc comment describing what it must do, and the
workspace carries no Kafka client.

So two replicas means two independent engines, each with its own WAL, each holding
only the writes that happened to reach it. **They will diverge**, silently, and
round-robin traffic across them will return different results for the same query.

The Helm chart warns in `NOTES.txt` and the operator sets a
`ReplicationSupported: False` condition. Neither will stop you. Keep
`replicas: 1`, and plan a maintenance window for upgrades, because with one replica
a rolling restart is a full outage.

---

### How do I back up?

**Back up the volume.** In v0.1 snapshots are written to the local data directory
and never uploaded anywhere.

The practical route is your CSI driver's `VolumeSnapshot`, or whatever your cloud
provider offers for the underlying disk. A crash-consistent snapshot is fine: the
data directory is exactly what kausd recovers from after an unclean stop, and
recovery is the normal boot path, not an exceptional one. For a clean copy, scale
to zero first — it is a single-replica deployment anyway, so the outage is the same.

You can also copy the directory out:

```sh
kubectl -n search exec kaus-0 -- tar -cf - -C /var/lib/kaus . > kaus-backup.tar
```

To restore: scale to zero, restore the PVC from the snapshot (naming it
`data-<statefulset>-0` so the StatefulSet adopts it), scale back up, and watch
`/readyz`. Full procedure in [deployment.md](deployment.md#backup-and-restore).

Two things to actually do:

1. **Alert on snapshot age.** If snapshotting silently stops, every restore replays
   more log than the last one, and you find out on the worst possible day. Alert
   when there is no new snapshot in more than 2× `snapshotIntervalS`.
2. **Perform a restore.** A backup you have never restored is a hypothesis.

---

### What is the licence?

**Apache-2.0.** The full text is in [LICENSE](../LICENSE).

That covers the engine, the CLI, the Helm chart and the Kubernetes operator. There
is no dual licence, no open-core split, no Server Side Public License and no
Elastic Licence. Tantivy, which Kaus is built on, is MIT.
