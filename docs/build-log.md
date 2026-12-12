# Build log

What has been built, what was measured, what was tried and rejected, and what
is left. Written so the next person — or the next session — can pick the work
up without re-deriving any of it.

Everything here is a measurement or a decision, not a plan that was never run.
Where a number appears, it was taken on the machine, and the way it was taken
is stated, because two of the conclusions below changed once the instrument
was fixed.

---

## 1. Memory

### Where it started, and where it is

Measured on documents of ~19 fields and ~354 bytes, loaded through the bulk
API and left to settle. The figure is the server's whole physical footprint,
not the store's.

| build | 2M docs | 4M docs | slope |
|---|---|---|---|
| `serde_json::Value` + system malloc | 6,974 MB | — | — |
| bytes + jemalloc | 1,402 MB | 2,535 MB | 560 B/doc |
| + dictionary compression | 798 MB | 1,278 MB | 240 B/doc |
| **+ bodies in a file** | **662 MB** | **1,055 MB** | **196 B/doc** |

**10.5× at 2M documents**, at unchanged query latency and within 2% of the
original write throughput.

### The four changes, and why each one worked

**1. Sources are held as bytes, not as a parsed `Value`.**
`serde_json::Value` costs by *field count*, not by size: every field name is
its own `String` allocation. Nineteen small fields cost 2.7 KB for 354 bytes
of source. This alone is worth 4%, because the allocator keeps the freed
pages.

**2. jemalloc, with `dirty_decay_ms:1000,muzzy_decay_ms:1000`.**
Alone it is worth 9%, because the parsed tree is live data no allocator can
reclaim. `vmmap` on a 2M-document server showed 6.3 GB of virtual `Malloc
Small`, 833 MB resident and 5.5 GB swapped, with nothing using it.

**Together these two are 5.0×.** Neither is worth much without the other,
which is why the matrix above has four rows and not two.

**3. Bodies are compressed against a trained dictionary.**
zstd alone is no use on a 350-byte payload: the input ends before the
compressor has built a model of it. A dictionary trained on the first 2,000
bodies supplies that model up front and the same payload falls to **73 bytes**.
Bodies written before training are repacked when it finishes, and each record
remembers which form it is in, so a write landing during training is never
read with the wrong decoder.

**4. Bodies live in an append-only file, not the heap.**
They are the larger half of what the store holds and the half a query almost
never reads — a query reads the sources of the documents it returns, not of
the corpus. In the heap each cost a separate 80-byte allocation for 73 bytes
of data.

### Things that were tried and are not worth doing

Both of these looked right by reasoning and were killed by measurement. That
is the reason this file exists.

| idea | measured | verdict |
|---|---|---|
| slab allocator for bodies | **216 B/doc** against 213 for the boxed layout it would replace | **worse.** jemalloc's size classes already pack a 73-byte body into 80, and the arena's own slack cancels the gain |
| raise the compression level | level 15 + 256 KB dictionary: 63 B/body against 73, at **a quarter** of the compression rate | not worth it. Level 3 is kept |
| `doc_values: false` on most fields | 6,990 MB at 2M, against 6,974 | fast fields were never the driver |

### The instrument matters

Process footprint **cannot** compare layouts under jemalloc: it returns pages
on a decay timer, so a delta taken around a short measurement is noise. One
delta came back **negative**, and an earlier run of the same comparison gave
"slab 105 B/doc, boxed 120" — the opposite of the truth.

`crates/kaus-docstore/examples/memcost.rs` now runs under jemalloc and reads
the allocator's own `stats.allocated`. Use it for any further layout work:

```
cargo run --release -p kaus-docstore --example memcost -- 2000000 --candidates
```

### The 7.5 GB goal — designed and measured, NOT built

Target: a 59M-document corpus of ~19 fields in **under 8 GB**. At today's
196 B/doc that is ~11.9 GB.

Bodies are already out of RAM, so the only thing left that scales with the
corpus is **the key**. An `Arc<str>` per document is 16 bytes of pointer in
the entry plus a heap allocation carrying a 16-byte refcount header.

Measured at 2M documents, with the body already in a file:

| map layout | B/doc |
|---|---|
| id as the key (today) | 133 |
| 128-bit hash | 117 |
| 64-bit hash | 84 |
| **64-bit hash + packed record** | **59** |
| one word → one word (bound, not buildable) | 42 |

Both halves are needed. The hash alone reaches 84 B/doc → ~9 GB, which
misses. Packing is what makes it fit: a 32-bit version, and offset and length
in one word — 40 bits of offset reaches a terabyte of bodies, 24 bits of
length caps a document at 16 MB, **which must be enforced with a clear error
rather than a silent truncation.**

Projection: 196 − 74 = **~122 B/doc → ~7.5 GB at 59M**. Marginal, and not to
be promised until the server is measured end to end.

**The collision design, which is the part that makes it safe.** A 64-bit hash
collides: at 59M documents the chance of at least one collision is roughly 1
in 10,000. Small is not never, and a collision would silently return the wrong
document.

- Reads stay pure-RAM. No verification, no extra I/O.
- Only a **write whose hash already exists** reads one body, to tell an
  overwrite of the same document from a genuine collision.
- Genuine collisions go to a small overflow map keyed by the full id.
- A bulk load of new documents almost never takes that path.

Ids must therefore be written alongside the bodies in the spill file —
which `persist` and `for_each` need anyway, since they get ids from the map
today.

---

## 2. What is in the code

| crate / file | what it holds |
|---|---|
| `crates/kaus-docstore/src/lib.rs` | the store: sharded map, dictionary training and repack, spill |
| `crates/kaus-docstore/src/spill.rs` | the append-only body file: buffered appends, positional reads, rewrite-when-half-waste |
| `crates/kaus-docstore/examples/memcost.rs` | every measurement above; the only sanctioned instrument |
| `crates/kaus-snapshot/src/store.rs` | the `SnapshotStore` trait — the seam a backend plugs into |
| `crates/kaus-snapshot/src/remote.rs` | object-storage backend (see §3) |
| `crates/kaus-snapshot/src/repository.rs` | named repositories, OpenSearch-shaped. **`Fs` only so far** |
| `crates/kaus-api/src/routes/repositories.rs` | the repositories API. **Assumes a filesystem path in four places** |

### The spill, in one paragraph

Append-only. Appends are buffered (256 KB) because one body is far smaller
than a syscall is worth — unbuffered this cost 6% of write throughput,
buffered it costs 2%. A body not yet written is served from the buffer, so a
read-after-write cannot miss. Reads are positional: no seek, no lock, no
cursor another thread can move. The file **must not** live inside `docs/`,
which snapshots copy wholesale. Overwrites and deletes strand bytes, so the
store tracks the live fraction and rewrites the file when half is waste.

---

## 3. Durability and replication

The `SnapshotStore` trait already exists and `LocalSnapshotter::with_backend`
already takes one, so the seam is built. No consistency logic belongs in a
backend: what is frozen, in what order, under which lock is decided in
`LocalSnapshotter` and is the same wherever the bytes land.

### Stage 1 — snapshots to object storage

**Backend: done.** `RemoteSnapshotStore` over `object_store` 0.14 (`aws`
feature), so `s3://`, `file://` and `memory://` all work. 15 tests, run
against `memory://` and `file://` so the code under test is the real code.

The one thing object storage does not give you: there is no atomic directory
rename, so completeness is built out of **ordering**. Every file is uploaded
before `CHECKPOINT.json`, and the checkpoint goes last. `list` already treats
a snapshot without a checkpoint as incomplete, so an interrupted upload is
invisible exactly as an interrupted local one is. That ordering is a pure
function, `upload_order`, so it can be asserted on rather than commented.

Two API notes that cost time: `ObjectStore::put`/`get`/`delete` live on
`ObjectStoreExt`, which is **not dyn-safe**. Through `Arc<dyn ObjectStore>`
use `put_opts`, `get_opts` and `delete_stream`.

**Wiring: done** (#15). `RepositoryKind::S3 { bucket, base_path }` with a
`check()` that rejects a bucket containing `://` or `/` -- a `location` and a
bucket name look alike enough that someone will paste one into the other.
`repositories.rs` goes through `SnapshotStore` rather than `read_dir`, and
`engine.backup_to` takes a repository rather than a path.

The API accepts no credentials. `access_key`, `secret_key` and
`session_token` are refused with an error that points at the environment and
at IRSA, because a credential in a repository definition is a credential in
whatever holds the repository definitions, and it outlives the person who put
it there.

Round-tripped against a real S3 server in CI, not a mock. Getting one was
most of the work: Bitnami's MinIO image is retired, `quay.io/minio` is 401,
`dl.min.io` is 410, and LocalStack now wants an auth token. `adobe/s3mock`
works, with the bucket created explicitly -- it ignores `initialBuckets`.

### Stage 2 — replicas that follow the write log

**Done** (#17, #19). Not the shape this document originally proposed.

The original plan had replicas pull segments from the object store. The
simpler thing turned out to be already half-built: `SPEC.md` had described two
deployment modes over one write path from the beginning, and `EventSource` was
the seam, with `WalSource` its only implementation. So the second
implementation is a Kafka partition, and the writer is untouched.

`WriteLog` is either the local file or the partition; nothing above it knows
which. A leader appends and applies in one critical section exactly as before.
A follower never appends and reads the same partition from its own position.
That is the whole protocol: no heartbeat, no handshake, nothing between the
two nodes to get out of step. They agree because they applied the same events
in the same order, not because they compared notes.

No consumer groups, deliberately. A group divides records among its members so
each is handled once, which would give two replicas half the corpus each.
Every replica reads the whole partition.

Three mistakes worth keeping, because all three were quiet:

- **The replay cursor is the log's offset, never a count of what was
  applied.** `apply_batch` skips what the snapshot already covers, so the two
  differ on every replay that overlaps a checkpoint -- which is every replay.
  Advancing by the applied count re-reads the same records forever.
- **Replaying is not being searchable.** Twice: once in the boot replay, once
  in the follower loop. An index that holds its whole tail and can find none
  of it looks exactly like lost data, and the node reports itself healthy.
  The boot replay was caught by an existing test; the follower loop only by
  the broker tests, because catching up at boot commits and tailing did not.
- **The follower's write guard has to come before the preconditions.** A
  delete of a document it had not yet replicated came back `document not
  found`: true, and it would have sent whoever read it hunting for missing
  data rather than looking at the node they had addressed.

### Stage 3 — surviving a handover

**Fencing: done** (#21). A node had a role, but nothing enforced it beyond
that node's own opinion of itself. A leader that is partitioned, paused by a
long GC, or restarted into the wrong flag keeps producing -- and a handover is
exactly when that happens, because the old leader does not find out at the
instant the new one starts.

The broker will not help: `rskafka` 0.6 hardcodes `is_transactional: false`
and `producer_epoch: -1`. No idempotent producer, no transactions, no fencing
to lean on.

So the log does it, being the only thing the two nodes share. Every event
carries the leadership it was written under; every applier ignores anything
older than the newest it has seen. The stale events still arrive -- nothing
can stop that -- and are never applied by anyone, including their own author
once it catches up. **No node has to be stopped, reached, or even
reachable**, which is the property worth having, because the case you need it
in is the case where you cannot talk to the node you want to stop.

An epoch is the log offset at promotion. Two nodes promoted against the same
offset tie; node identity breaks it. Which one wins does not matter, and the
test asserts the thing that does: two independent appliers fed the same events
**agree**. Asserting a preferred winner would have passed while testing
nothing.

A fenced event advances the offset fence like any other. Skipping it would
turn a stale write into a gap and the writer would refuse every good event
after it -- a dead node silently wedging a healthy one.

A single writer never claims an epoch, so nothing is ever fenced and old
events decode as unclaimed. That is every deployment that exists today.

**Promotion policy: not built, and it belongs in the operator.** Fencing makes
a handover *safe*; it does not decide *when* one happens. Kubernetes already
has the primitive -- a `Lease`, with real mutual exclusion from the API
server's optimistic concurrency -- and the operator already exists and already
talks to the API server. Putting election in the engine would mean
reimplementing that, worse, in a process that cannot see the cluster.

The earlier advice in this document was to stop before Stage 3 because the
index is derived data whose source of truth is a primary database. That
reasoning still holds for *automatic* failover. It does not hold for
*rollouts*, which are the actual ask: a rollout is a planned handover, it
happens on every deploy, and without fencing every one of them has a window
where two nodes believe they are the writer.

### An architecture note worth keeping

Aurora read replicas do **not** read from S3. They attach to the same
distributed cluster volume, six copies across three availability zones. S3 is
backups and point-in-time recovery only. Any design that reasons from
"replicas read the snapshot in S3" is reasoning from a false premise.

---

## 4. CI, and the two bugs it did not catch

`.github/workflows/ci.yml`, eight jobs, on every pull request.

CI had been **red on `main` for five commits** before this work. Three causes,
none a defect in the engine, all now fixed and guarded:

**The container image had not built since two crates landed.** The Dockerfile
names every crate by hand so the dependency build stays cached — the one list
a new crate silently invalidates. A hygiene job now compares it against
`crates/` in both directions.

**Two validation steps had never validated anything.** `kubectl apply
--dry-run=client` is not a client-side check: it fetches the OpenAPI schema
from a cluster, and on a bare runner fails on connection refused. They now use
`kubeconform` — except for the CRD, because upstream excludes
`CustomResourceDefinition` from the standalone schema set (confirmed: the
published schema is a 404). A CRD is checked structurally instead, by
`scripts/check-crd.py`, against the rules the API server enforces.

**That checker is itself checked.** CI breaks a copy of the CRD three ways and
requires a rejection for each. A validator that quietly stops validating is
the failure this pipeline already had.

### The chart bug, and why only a real cluster found it

On Kubernetes 1.29 the chart created a StatefulSet and **no pod, ever**.
`helm install` exits 0 and reports success. The only evidence was one event:

```
create Pod kaus-0 in StatefulSet kaus failed error: Pod "kaus-0" is invalid:
spec.containers[0].lifecycle.preStop: Required value: must specify a handler type
```

`PodLifecycleSleepAction` is alpha and off before 1.30 — the cluster says so:
`kubernetes_feature_enabled{name="PodLifecycleSleepAction",stage="ALPHA"} 0`.
The API server does not reject the field, it **strips** it, storing
`{"preStop":{}}`. The StatefulSet is valid; every pod it creates is not.

`helm lint`, `kubeconform -strict` (its schemas come from master, where the
field is valid) and even `kubectl apply --dry-run=server` against a real 1.29
API server **all passed**. No dry run creates a pod.

So CI now installs the chart on real 1.29 and 1.31 clusters with kind, waits
for a ready pod, and asserts what the API server **stored** rather than what
the template rendered. Keep that job. It is the only one that could have
found this.

---

## 5. Ground rules for this repository

- **Nothing about any private deployment goes in this repo** — no index
  names, mappings, infrastructure, internal identifiers or cost figures. Run
  a scan before every commit.
- Every change lands through a pull request with CI green, and a tracking
  issue.
- Measure before building. Two plausible designs in this log were killed by
  one measurement each.

---

## 6. What is left

1. **Promotion policy in the operator** — a `Lease` for election, and a
   rollout that promotes a follower, waits for it to catch up, then restarts
   the old leader. Fencing (#21) makes this safe; nothing yet makes it happen.
   This is the last piece of the original ask.
2. **The 7.5 GB change** — designed and measured in §1, deliberately not
   built yet, on the user's instruction to note the target and move on.

Done since this document was first written: Stage 1 wiring (#15), chart log
levels (#13) and the runtime `/v1/_logging` endpoint, Stage 2 (#17, #19), and
fencing (#21).

### A note on how the tests have been earning their keep

Every bug in this document was found by a test, and in each case by a test
that ran something real rather than a mock: an index restarting, a follower
reading from an actual broker. None of them would have been caught by
reading the code, and three of the four were silent — a healthy node,
reporting itself caught up, serving wrong answers.

That is the argument for the broker and S3 jobs in CI costing what they cost.
They have each found something the unit tests did not.
