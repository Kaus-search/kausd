# FAQ

Short answers. The README covers [when not to use Wagon](../README.md#is-wagon-for-you)
and [what is not built yet](../FEATURES.md#not-implemented);
[FEATURES.md](../FEATURES.md) is the complete inventory.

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

---

### Why is my BM25 score different from OpenSearch?

Because **Wagon computes IDF globally over one full copy, and a sharded engine
computes it per shard.** In OpenSearch a term's inverse document frequency is
derived from the documents in the shard that answered, so the same document can
score differently depending on where it landed. Wagon has one copy of everything, so
there is one IDF.

Rank order between the two is close. **Absolute scores are not.**

The practical consequence: anything that tiers results by absolute score — a
`min_score` cutoff, a relevance threshold in a client, `if (score > 4.2)` — needs
re-tuning against Wagon's own distribution. Logic that uses only rank order is
unaffected.

This is a design consequence, not a bug, and it is the first thing to check when a
migrated query looks wrong. See
[docs/opensearch.md](opensearch.md#migrating-an-index) and
[docs/adr/0001-single-machine-full-copy.md](adr/0001-single-machine-full-copy.md).

Two smaller sources of difference: `filter` clauses in Wagon score **exactly zero**
(they are wrapped in a zero-boost constant-score query), and `script_filter`
matches score **0.0** rather than the inner query's score.

---

---

### Can I run more than one replica?

**Yes, since replication landed** -- and this answer used to say no, which is worth
saying plainly because the old answer is probably still in someone's cache.

Every node replays one shared ordered log, a Kafka or Redpanda partition with
exactly one partition. One node leads and writes; the others follow and serve
reads. Promotion is fenced by an **epoch** stamped into the log itself: a promoted
node claims a new epoch, and every node ignores an event carrying an older one, so
a deposed leader's writes are rejected everywhere without anyone having to reach it
or shoot it in the head.

Roles change without a restart:

```bash
curl -XPUT localhost:8080/v1/_cluster/role -d '{"role":"leader"}'
```

What is still missing is the decision, not the mechanism: **nothing yet decides when
to promote.** That is an operator action or an API call, not a controller watching a
lease. So you get replicas, read scaling and a safe manual failover -- not automatic
failover.

The Helm chart deploys it (`replication.enabled`), and so does the operator. See
[deployment.md](deployment.md).

---

### How do I back up?

**Snapshot repositories**, in OpenSearch's shape, to a filesystem or to S3:

```bash
curl -XPUT localhost:8080/v1/_snapshot/backups \
  -d '{"type":"s3","settings":{"bucket":"my-bucket","base_path":"wagon"}}'
```

Credentials come from the environment, the way every other AWS client reads them.
The API refuses `access_key`/`secret_key` in the repository body rather than
storing them.

**Restoring is an HTTP call** against a running node:

```bash
curl -XPOST localhost:8080/v1/_snapshot/backups/nightly/_restore \
  -d '{"indices":["posts"]}'
```

One call restores across the cluster -- the node you ask passes it to the nodes
the backup's own placement names. There is no `wagonctl restore`; the call above is
the whole interface.

It will not restore **over** an index that already exists, and says so. Swapping the
files an index is serving from means quiescing it, swapping them and reopening it,
and getting that wrong costs data rather than uptime; creating an index is a problem
every boot has already solved. So rolling an index back is two steps -- restore under
another name and move the alias, or delete the index and restore -- and you can see
the state at each point.

Backing up the volume also works -- a crash-consistent snapshot is fine, because the
data directory is exactly what wagond recovers from after an unclean stop, and
recovery is the normal boot path rather than an exceptional one.

---

### Is it production-ready?

No. One author, no production users, and **everything is permitted until you
configure otherwise** -- an unconfigured wagond authenticates nobody, so every
endpoint, index deletion included, is open to anything that can reach the port. It
says so loudly at startup, which is the only reason that default is defensible.

What is solid: the engine passes 1,083 tests, a differential suite against a
real OpenSearch on 60 query shapes, and an end-to-end script against a real server.
Authentication, authorization, TLS, per-request cost limits and a rate limit all
exist now. What is absent is automatic failover, rebalancing, schema propagation,
security finer than a whole index, and anyone else's production experience.

---

### What is the licence?

Apache-2.0, the same licence as OpenSearch. See [LICENSE](../LICENSE).
