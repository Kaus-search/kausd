# Deploying Kaus

Three ways to run it — Docker, Helm, the operator — and, more importantly, what
the thing you are running actually does when a pod dies, when you scale it, and
when you upgrade it.

Read [the state model](#the-state-model) first. Every operational decision
below follows from it, and most of the ways people get this wrong come from
assuming Kaus behaves like a sharded engine.

---

## v0.1: what exists and what does not

This matters more than anything else on this page.

**Implemented:** a single kausd process. Writes go to a local write-ahead log,
are applied to the Tantivy index, the counter store and the doc store, and are
periodically snapshotted together with the log offset. On restart the process
restores the newest snapshot and replays the log from the saved offset.

**Not implemented:**

- **The Kafka/Redpanda-sourced replicated mode** described in `SPEC.md`. There
  is no shared ordered log. Running more than one replica gives you N
  independent engines that each hold only the writes that happened to reach
  them. **They will diverge.** Until the shared log ships, one replica is the
  only correct production configuration. The Helm chart warns in `NOTES.txt`
  and the operator sets a `ReplicationSupported: False` condition; neither will
  stop you.
- **Snapshot upload to object storage.** `SPEC.md` describes snapshots going to
  object storage so a booting replica can restore from there. v0.1 snapshots to
  the local data directory. Backup therefore means backing up the volume — see
  [backup and restore](#backup-and-restore).
- **Authentication and authorisation.** The HTTP API is wide open to anything
  that can reach the port. Do not put it on a public Ingress; put your own
  gateway in front. The Helm chart deliberately ships no Ingress template.
- **TLS.** kausd serves plain HTTP. Terminate TLS in front of it.
- **Snapshot retention/pruning by the operator.** `spec.snapshot.retain` is
  recorded, not enforced.
- **Index creation by the operator.** `spec.indices` is materialised into a
  ConfigMap and mounted; nothing calls the API to create the indices.

---

## The state model

Each replica holds a **full copy of all the data**. It is built by replaying an
ordered write log, with periodic snapshots to bound how much of that log has to
be replayed.

There is **no sharding**, **no leader election** and **no cluster consensus**.
Replicas are interchangeable: any of them can answer any query, and none of
them is a primary.

Three stores per index, in one process, all covered by the same snapshot:

- the **Tantivy index** — text, filters, columnar fast fields;
- the **counter store** — `id → {name → number | set}`, mutated in place, read
  during scoring (this is the engine's reason to exist: a like must not cost a
  reindex);
- the **doc store** — versioned records served from a map, so a read is
  immediately consistent without touching the index.

Four consequences you will keep running into:

1. **A replica that dies loses nothing.** Everything it held is derivable from
   the snapshot plus the log. It restores and replays.
2. **Scaling out moves no data.** A new replica is another full copy. Nothing
   is taken off the existing ones, nothing is rebalanced, no handover happens.
3. **Scaling out is not fast.** "No rebalancing" is not "instant". The new
   replica has to get a volume, restore a snapshot and replay. That is minutes,
   not seconds.
4. **Startup is slow and that is normal.** `/readyz` is false for the whole
   restore-and-replay. This is why the probes are wired the way they are.

### Health endpoints

| Endpoint | Means | Use it for |
|---|---|---|
| `/healthz` | the process is up | liveness probe, container HEALTHCHECK |
| `/readyz` | snapshot restored, log replayed, serving | readiness probe, startup probe, load balancer |
| `/metrics` | Prometheus text format | scraping |

**Never put liveness on `/readyz`.** A replica that is still replaying is alive
and deliberately not ready. A liveness probe on `/readyz` restarts it, which
starts the replay again, which fails the probe again. That is a crash loop you
built yourself.

---

## Running with Docker

### Quick start

```sh
docker compose up
```

That builds the image, starts one kausd on `http://localhost:8080` with a named
volume, and loads the demo corpus in `deploy/seed/demo.json` via `--seed`, so
you get a working engine rather than an empty one.

```sh
curl -s localhost:8080/healthz
curl -s localhost:8080/readyz

# The query AST is externally tagged: every node carries "type".
curl -s -XPOST localhost:8080/v1/indices/products/_search \
  -H 'content-type: application/json' \
  -d '{"query":{"type":"match","field":"title","text":"keyboard"},"size":3}'
```

The seed is applied on **every** boot. Indices that already exist are left
alone, but the documents and counter ops are re-applied each time, bumping each
document's version. For a fixed demo corpus that changes nothing you can see,
but it is not a no-op — `--seed` is for demos and schema bootstrapping, not for
loading real data.

### The image

`docker build -t kaus:dev .` produces a two-stage image: a pinned
`rust:1.100-bookworm` builder, and a `debian:bookworm-slim` runtime carrying
only `kausd`, `kausctl`, `ca-certificates` and `curl`.

- runs as uid/gid **65532**, non-root, with no shell access needed;
- `VOLUME /var/lib/kaus` for the data directory;
- `EXPOSE 8080`;
- `HEALTHCHECK` on `/healthz` (not `/readyz` — Docker would otherwise mark a
  perfectly healthy, still-replaying container unhealthy);
- `KAUS_*` defaults set so `docker run` needs no arguments.

It is Debian-slim rather than distroless for exactly one reason: the
`HEALTHCHECK` needs something that speaks HTTP, and `bookworm-slim` ships
neither `curl` nor `wget`. If you do not want `curl` in the image, switch the
runtime base to distroless and drop the `HEALTHCHECK`; do not leave a
`HEALTHCHECK` pointing at a binary that is not there.

The build uses `--locked` by default. If the lockfile is behind the crate
manifests mid-refactor, build with `--build-arg CARGO_LOCKED=` — but fix the
lockfile rather than making that a habit.

### Configuration

Every flag has a matching `KAUS_*` environment variable. The flag wins.

| Flag | Env | Default | What it costs you |
|---|---|---|---|
| `--data-dir` | `KAUS_DATA_DIR` | `./data` (image: `/var/lib/kaus`) | — |
| `--addr` | `KAUS_ADDR` | `0.0.0.0:8080` | — |
| `--commit-interval-ms` | `KAUS_COMMIT_INTERVAL_MS` | `1000` | lower = fresher reads, more CPU and segment churn |
| `--snapshot-interval-s` | `KAUS_SNAPSHOT_INTERVAL_S` | `300` | lower = faster restarts, more I/O. `0` disables periodic snapshots; one is still taken on clean shutdown |
| `--wal-sync` | `KAUS_WAL_SYNC` | `interval` | `always` = slowest, loses nothing. `never` = fastest, loses the tail on a hard kill |
| `--writer-threads` | `KAUS_WRITER_THREADS` | `2` | higher = more parallel indexing, but each thread seals a segment of its own at every commit, so more to merge. `0` = one per core |
| `--writer-heap-mb` | `KAUS_WRITER_HEAP_MB` | `0` (= 128 MB) | the indexing buffer, divided across the indexing threads. Too small for the thread count is raised, not refused |
| `--write-streams` | `KAUS_WRITE_STREAMS` | `1` | higher = writes stop queueing behind one lock. Part of the on-disk layout: it cannot be changed on an index that has data. See [docs/throughput.md](throughput.md) |
| `--log-format` | `KAUS_LOG_FORMAT` | `text` (image: `json`) | — |
| `--log-level` | `KAUS_LOG_LEVEL` | `info` | accepts a full `RUST_LOG`-style filter |
| `--seed` | `KAUS_SEED` | unset | a JSON corpus loaded at boot |
| `--search-timeout-ms` | `KAUS_SEARCH_TIMEOUT_MS` | `5000` | deadline for a search that sets no `timeout_ms` |
| `--shutdown-grace-ms` | `KAUS_SHUTDOWN_GRACE_MS` | `0` | keep serving this long after SIGTERM so the load balancer sees `/readyz` go red first |

---

## Running with Helm

```sh
helm install kaus deploy/helm/kaus \
  --namespace search --create-namespace \
  --set persistence.size=100Gi \
  --set persistence.storageClass=gp3
```

Chart at `deploy/helm/kaus`. `helm lint deploy/helm/kaus` and
`helm template deploy/helm/kaus` before anything else.

### What it creates

| Object | Why |
|---|---|
| StatefulSet with `volumeClaimTemplates` | each replica keeps a local full copy, its WAL and its snapshots. A stable volume turns a pod restart into a short replay instead of a rebuild from the start of the log |
| Service (ClusterIP) | client-facing. Round-robin is correct — every ready replica holds everything |
| Service (headless) | stable per-pod DNS, with `publishNotReadyAddresses: true` so you can reach a replaying replica's `/metrics` |
| ConfigMap | the effective config, for humans, plus an optional seed corpus |
| ServiceAccount | no RBAC, no token mounted. kausd never calls the Kubernetes API |
| PodDisruptionBudget | only when replicas > 1 (see below) |
| HorizontalPodAutoscaler | off by default (see below) |
| ServiceMonitor | behind `metrics.serviceMonitor.enabled` |

### Probes

```yaml
startupProbe:   /readyz  period 10s  failureThreshold 60   # 10 minutes of replay
readinessProbe: /readyz  period 5s   failureThreshold 6
livenessProbe:  /healthz period 10s  failureThreshold 6
```

A `startupProbe` rather than a large `initialDelaySeconds`: the cold start gets
a long budget, and once the replica is up readiness stays sharp. For a large
dataset, raise `probes.startup.failureThreshold` — a replica killed mid-replay
restarts the replay from the snapshot, so an under-sized budget turns a slow
start into an infinite one.

### Shutdown

```yaml
lifecycle.preStopSleepSeconds: 5     # endpoints propagate before SIGTERM
config.shutdownGraceMs: 5000         # keep serving after SIGTERM, /readyz red
terminationGracePeriodSeconds: 120   # final commit and snapshot
```

The two drain settings stack: the `preStop` sleep delays SIGTERM so endpoint
removal propagates, and `shutdownGraceMs` keeps serving after it so anything
still pointing at the pod sees `/readyz` go red. Then the grace period gives
the writer time to finish an in-flight commit and write a final snapshot.

Too short a grace period is **not data loss** — the WAL is already on disk, and
the replica replays on the way back up. It just makes the next start slower.

### PodDisruptionBudget

The chart creates one **only when replicas > 1**. At one replica,
`minAvailable: 1` means no voluntary eviction can ever succeed, so every node
drain hangs until a human notices and deletes the PDB. A single-replica Kaus
has no availability to protect; pretending otherwise just breaks cluster
maintenance.

### Autoscaling

Off by default, and think before turning it on. Scaling out is simple — another
full copy, no rebalancing — but it is not quick: a new replica provisions a
volume, restores a snapshot and replays. That is a reasonable response to load
growing over hours and a useless response to a traffic spike. If you need to
survive spikes, run the replicas in advance.

Memory is also a poor signal here: the resident set is mostly mapped index data
and page cache, which tracks corpus size rather than load.

### Spreading the replicas

`podAntiAffinity` (default soft) and `topologySpreadConstraints` (default
`ScheduleAnyway` across zones). This is **purely** about availability. Two full
copies on one node is not incorrect — it just means one node failure takes out
two copies. Switch to `podAntiAffinity.type: hard` only if you would rather a
pod stayed `Pending` than shared a node.

### Security posture

Non-root (65532), read-only root filesystem, all capabilities dropped,
`seccompProfile: RuntimeDefault`, no privilege escalation. The only writable
paths are the data PVC and a `tmp` emptyDir.

### Values worth setting on day one

| Value | Default | Think about |
|---|---|---|
| `replicaCount` | `1` | leave it at 1 for v0.1 |
| `persistence.size` | `20Gi` | index + doc store + counters + WAL + a snapshot being written. Not just the raw documents |
| `persistence.storageClass` | cluster default | every read is served from this volume; use something fast |
| `config.commitIntervalMs` | `1000` | your read-freshness target |
| `config.snapshotIntervalS` | `300` | your restart-time budget |
| `config.walSync` | `interval` | `always` if losing the tail of the log is unacceptable |
| `resources` | 500m / 2Gi | no CPU limit by default, on purpose: throttling the request path turns a latency target into a lottery |

---

## Running with the operator

See [`operator/README.md`](../operator/README.md) for the full CRD reference,
install instructions and the list of what the operator does not do yet.

```sh
kubectl apply -k operator
kubectl apply -f operator/examples/kauscluster-minimal.yaml
kubectl -n search get kausclusters
```

### Chart or operator?

| | Helm | Operator |
|---|---|---|
| Install | `helm install` | CRD + Deployment, then a `KausCluster` per instance |
| Config drift | corrected on the next `helm upgrade` | corrected continuously, by server-side apply |
| Status | `kubectl get sts` | `kubectl get kauscluster`, with phase and conditions |
| Many instances | one release each | one CR each, one controller |
| Maturity | ships every object the chart needs | no leader election, no metrics, no webhook — see its README |

They are not meant to be combined on the same instance. Pick one.

---

## What happens when…

### A pod is lost

Nothing is lost. The replica's data directory survives on its PVC; the pod
comes back with the same identity, restores the newest snapshot and replays the
WAL from the saved offset. It stays out of the Service until `/readyz` is true.

How long that takes is `snapshotIntervalS` plus write rate. If restarts are
slow, the answer is to snapshot more often — there is then less log to replay.

If the PVC itself is lost (node-local storage, a deleted volume), the replica
starts empty and **in v0.1 there is nothing to recover from**, because there is
no shared log and no object-storage snapshot. That is the single biggest reason
`replicas: 1` on a local disk is not a production posture, and why
[backup](#backup-and-restore) matters now rather than later.

### You scale out

`spec.replicas` or `replicaCount` goes up. The StatefulSet creates another pod
with its own PVC. It restores and replays and then starts serving. Nothing
moves off the existing replicas, nothing is rebalanced, no handover happens.
Expect minutes.

In v0.1, with no shared log, the new replica only ever sees writes sent to it
directly — which is why multi-replica is not usable yet.

### You scale in

Removed replicas take nothing with them that the others do not already have.
The PVCs are **retained** by default (`persistence.retentionPolicy.whenScaled:
Retain`), so scaling back out reuses a warm volume instead of replaying from
scratch. Delete them deliberately when you are sure.

### You upgrade

Bump `image.tag` (Helm) or `spec.version` (operator). The StatefulSet rolls
pods one at a time, newest ordinal first; each one drains, writes a final
snapshot, restarts on the new image, restores, replays and rejoins.

With one replica, that is a full outage for the length of one restart. There is
no way around it in v0.1: the second copy you would roll through does not
exist. Plan the window.

Check the release notes for a snapshot format change before upgrading. A new
binary that cannot read the old snapshot will replay the whole log instead, if
it can read that — and if it cannot, you are restoring from backup.

### A config value changes

Both the chart and the operator render `KAUS_*` as explicit `env` entries and
stamp a hash of the ConfigMap onto the pod template, so a config change rolls
the pods. It is not possible to change the config and have it quietly not take
effect until some unrelated restart.

---

## Backup and restore

In v0.1, snapshots are written to the **local data directory**. There is no
upload to object storage. So "backup" means backing up the volume.

### Volume snapshots (the practical option)

Use your CSI driver's `VolumeSnapshot`, or whatever your cloud provider offers
for the underlying disk:

```sh
kubectl -n search apply -f - <<'EOF'
apiVersion: snapshot.storage.k8s.io/v1
kind: VolumeSnapshot
metadata:
  name: kaus-data-0-backup
spec:
  volumeSnapshotClassName: csi-snapshot-class
  source:
    persistentVolumeClaimName: data-kaus-0
EOF
```

A crash-consistent volume snapshot is fine: the data directory is exactly what
kausd recovers from after an unclean stop, and recovery is the normal path, not
an exceptional one. For a clean snapshot, scale to zero first — it is a
single-replica deployment anyway, so the outage is the same either way.

### Copying the data directory out

```sh
kubectl -n search exec kaus-0 -- tar -cf - -C /var/lib/kaus . > kaus-backup.tar
```

This needs `tar` inside the image. The shipped runtime image has it (it is
Debian-slim); a distroless variant would not, and `kubectl cp` would not work
there either.

### Restoring

1. Scale to zero: `kubectl -n search scale statefulset kaus --replicas=0`.
2. Restore the PVC from the snapshot, or create a new PVC from it and name it
   `data-<statefulset>-0` so the StatefulSet adopts it.
3. Scale back up. kausd restores the snapshot inside the data directory and
   replays whatever WAL is there.
4. Watch `/readyz` — it goes true when the replay finishes.

### What to verify, regularly

That a restore actually works. A backup you have never restored is a hypothesis.
Specifically check that the snapshot in the restored directory is recent: if
snapshotting has silently stopped, every restore replays more log than the last
one, and you find out on the worst possible day.

---

## How big a machine

[sizing.md](sizing.md) measures it: memory, disk and CPU against OpenSearch on
the same corpus, with the extrapolation rules and what they are worth.

Three things from it that change how you deploy:

- **Budget three to four times the index size for the data directory.** The
  write-ahead log and the snapshot are most of a Kaus data directory, not the
  inverted index.
- **Writes to one index will not use a big machine.** One index tops out around
  four cores however many `--write-streams` you give it. Buy cores for query
  concurrency; give ingest more indices, not more hardware.
- **Memory is roughly 550 bytes a document** and has no configured ceiling, so
  a container memory limit is a hard stop rather than a target. Set it from a
  measurement at your own scale.

## What to monitor

`/metrics` on the main port, Prometheus text format. Enable
`metrics.serviceMonitor.enabled` for a Prometheus Operator install; the
ServiceMonitor targets the headless Service so each replica is a separate
target, which matters because the interesting numbers differ per replica.

The things that actually tell you something:

| Signal | Why it matters | Alert when |
|---|---|---|
| `/readyz` per replica | the single best health signal | not ready for longer than your expected replay time |
| **Snapshot age** | bounds restart time and is the backbone of recovery | no new snapshot in >2× `snapshotIntervalS`. This fails silently otherwise |
| **Replay progress on startup** | distinguishes "slow" from "stuck" | no progress for minutes |
| Commit duration vs `commitIntervalMs` | commits taking longer than the interval means the writer is behind | p99 commit > interval |
| Search latency p99 | the W1 target is <100ms on the request path | sustained breach |
| WAL size on disk | growing WAL means snapshots are not keeping up | growth without a matching snapshot |
| Disk used on the data PVC | index + docs + counters + WAL + snapshot in progress | >75% |
| Segment count | growth without merges means the commit interval is too aggressive | sustained growth |
| Restart count | a liveness probe on the wrong endpoint shows up here first | any unexplained restart |
| Memory RSS vs limit | mapped index data grows with the corpus, not with load | approaching the limit |

Two alerts worth having before anything else: **snapshot age** and **ready
replicas < desired**. The first is the only thing standing between you and a
very long outage; the second is the only thing that tells you your single
replica is not serving.

---

## Before this is genuinely production-ready

- The shared ordered log (Kafka/Redpanda), so more than one replica is useful.
  Until then, a single replica is a single point of failure with a restart-time
  RTO and a snapshot-interval RPO.
- Snapshots to object storage, so a replica can be rebuilt without the original
  volume and backups are not a volume-snapshot workaround.
- Authentication, authorisation and TLS on the HTTP API.
- A documented, tested restore drill, run on a schedule.
- Load testing against your real corpus to size `persistence.size`,
  `resources`, `commitIntervalMs` and `snapshotIntervalS` — the defaults here
  are reasonable starting points, not measurements.
- Dashboards and the alerts above, wired up before the first production write.
