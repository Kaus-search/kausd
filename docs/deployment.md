# Deploying Wagon

Three ways to run it — Docker, Helm, the operator — and, more importantly, what
the thing you are running actually does when a pod dies, when you scale it, and
when you upgrade it.

Read [the state model](#the-state-model) first. Every operational decision
below follows from it, and most of the ways people get this wrong come from
assuming Wagon behaves like a sharded engine.

---

## What exists and what does not

This matters more than anything else on this page.

**Implemented:** a wagond process whose writes go to an ordered log, are applied
to the Tantivy index, the counter store and the doc store, and are periodically
snapshotted together with the log offset. On restart it restores the newest
snapshot and replays the log from the saved offset. Beyond one process: an
index can be split into shards and those shards placed on named nodes, a shard
can have more than one copy, backups go to a filesystem or to S3 and come back
with one call, and the API can require credentials and serve HTTPS itself.

**Not implemented:**

- **Automatic promotion.** If the node leading a shard goes away, reads fail
  over to the copies and writes to that shard are refused until an operator
  changes the placement. Nothing decides *when* to promote, because choosing
  safely between two candidates needs agreement among a majority of nodes and
  Wagon has no component that provides one. A refused write is recoverable; two
  nodes both believing they lead one shard is not.
- **Rebalancing.** Placement is in the index's schema. Moving a shard to
  another node is an operator changing it, and nothing moves data on its own.
- **Catching a node up on a schema it missed.** Creating an index tells every
  node its placement names, and fails if one of them cannot be reached. That
  happens once. A node restored from a backup older than the index does not
  learn about it on its own.
- **Collapse and cursors across nodes.** A search that scatters returns hits,
  sorted pages and aggregations; these two still need a routing key. See
  [sharding.md](sharding.md).
- **Snapshot retention/pruning by the operator**, and in a repository.
  `spec.snapshot.retain` is recorded, not enforced. A repository's `retain` is
  refused outright, for the reasons under
  [Backup and restore](#backup-and-restore). wagond's own
  `--snapshot-retain` prunes the local snapshots and nothing else.
- **Shard and placement awareness in the operator.** It renders a StatefulSet
  of interchangeable full copies. An index spread across named nodes is
  configured by hand, not by the CRD, and the operator will not notice if the
  placement and the StatefulSet disagree.
  [`operator/README.md`](../operator/README.md) is the list that tracks the
  rest of what the operator does and does not do; it moves on its own schedule
  and a copy of it here goes stale.

---

## The state model

The default deployment is still the simple one, and the one both the chart and
the operator render: each replica holds a **full copy of all the data**, built
by replaying an ordered write log, with periodic snapshots to bound how much of
that log has to be replayed.

There is **no cluster consensus** and **no automatic leader election**. In that
default, replicas are interchangeable: any of them can answer any query.

The other shape — an index declaring `shards`, `routing_field` and
`shard_nodes`, so each node holds part of it — is configured by hand, with
`--node-id` and `--peer`. Everything below about restores, replay times and
probes applies to a node in either shape; what changes is that a node in the
second one holds a fraction of the data rather than all of it, and that losing
it costs the shards it led until an operator moves them.
[sharding.md](sharding.md) and [replication.md](replication.md) are the pages
for that.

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

That pulls the published image, starts one wagond on `http://localhost:8080` with a named
volume, and loads the demo corpus in `deploy/seed/demo.json` via `--seed`, so
you get a working engine rather than an empty one. To run your own checkout
instead, add the file that builds it:

```sh
docker compose -f docker-compose.yml -f docker-compose.build.yml up --build
```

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

`docker build -t wagon:dev .` produces a two-stage image: a pinned
`rust:1.100-bookworm` builder, and a `debian:bookworm-slim` runtime carrying
only `wagond`, `wagonctl`, `ca-certificates` and `curl`.

- runs as uid/gid **65532**, non-root, with no shell access needed;
- `VOLUME /var/lib/wagon` for the data directory;
- `EXPOSE 8080`;
- `HEALTHCHECK` on `/healthz` (not `/readyz` — Docker would otherwise mark a
  perfectly healthy, still-replaying container unhealthy);
- `WAGON_*` defaults set so `docker run` needs no arguments.

It is Debian-slim rather than distroless for exactly one reason: the
`HEALTHCHECK` needs something that speaks HTTP, and `bookworm-slim` ships
neither `curl` nor `wget`. If you do not want `curl` in the image, switch the
runtime base to distroless and drop the `HEALTHCHECK`; do not leave a
`HEALTHCHECK` pointing at a binary that is not there.

The build uses `--locked` by default. If the lockfile is behind the crate
manifests mid-refactor, build with `--build-arg CARGO_LOCKED=` — but fix the
lockfile rather than making that a habit.

### Configuration

Every flag has a matching `WAGON_*` environment variable. The flag wins. The
authoritative list is `crates/wagon-server/src/config.rs`, and `wagond --help`
prints it; what follows is all of it, grouped, with what each one costs.

#### The basics

| Flag | Env | Default | What it costs you |
|---|---|---|---|
| `--data-dir` | `WAGON_DATA_DIR` | `./data` (image: `/var/lib/wagon`) | — |
| `--addr` | `WAGON_ADDR` | `0.0.0.0:8080` | — |
| `--socket-addr` | `WAGON_SOCKET_ADDR` | unset | a second listener on its own port speaking length-prefixed binary frames over one long-lived connection instead of one HTTP message per request, for a client issuing thousands of small searches a second. **Off unless set**, and HTTP is unaffected either way. It is the same router behind it, so authentication, rate limiting and the cost limits all apply unchanged — but it has **no TLS of its own**, so on an untrusted network it needs a tunnel `--tls-cert` would not have needed. [docs/socket-protocol.md](socket-protocol.md) |
| `--socket-max-connections` | `WAGON_SOCKET_MAX_CONNECTIONS` | `1024` | socket connections held at once. Over it a connection is accepted only far enough to be told why it is closing, which is kinder than a reset the client has to guess at. The number you want is the number of client processes, not of requests: a client needing more throughput should pipeline on the connection it has |
| `--socket-max-frame-bytes` | `WAGON_SOCKET_MAX_FRAME_BYTES` | `67108864` | largest socket frame read, so a cap on what a client can make the server allocate before it has proved anything about itself. A frame over it gets one error frame and the connection closes — the payload was never read, so the server no longer knows where the next frame begins |
| `--log-format` | `WAGON_LOG_FORMAT` | `text` (image: `json`) | — |
| `--log-level` | `WAGON_LOG_LEVEL` | `info` | accepts a full `RUST_LOG`-style filter. It can also be changed at runtime through `PUT /v1/_logging` |
| `--engine` | `WAGON_ENGINE` | `tantivy` | `mem` is the in-memory reference implementation: same HTTP surface, naive matcher, no Tantivy. It exists so the contract can be tested against two implementations and is not a deployment option |
| `--shutdown-grace-ms` | `WAGON_SHUTDOWN_GRACE_MS` | `0` | keep serving this long after SIGTERM so the load balancer sees `/readyz` go red first |

#### Freshness, durability and indexing

| Flag | Env | Default | What it costs you |
|---|---|---|---|
| `--commit-interval-ms` | `WAGON_COMMIT_INTERVAL_MS` | `1000` | a floor, not a promise &mdash; see below. Lower = fresher reads, more CPU and segment churn |
| `--snapshot-interval-s` | `WAGON_SNAPSHOT_INTERVAL_S` | `300` | lower = faster restarts, more I/O. `0` disables periodic snapshots; one is still taken on clean shutdown — and disabling them also means the WAL is never released, because the log is retired at the last published snapshot's offset |
| `--snapshot-retain` | `WAGON_SNAPSHOT_RETAIN` | `3` | snapshots kept per index locally. Older ones are pruned after each new one. It does **not** prune backups in a repository |
| `--wal-sync` | `WAGON_WAL_SYNC` | `interval` | `always` = slowest, loses nothing. `never` = fastest, loses the tail on a hard kill |
| `--index-sync` | `WAGON_INDEX_SYNC` | `every-commit` | `on-demand` takes the fsync out of a Tantivy commit, so committing costs sealing and nothing more. Safe — the live index directory is not recoverable state, it is replaced from the newest snapshot at boot or replayed into from offset zero — but it means **every restart discards and rebuilds the index**, cleanly shut down or not, and `discarded_unsynced` in the recovery log is then normal. Worth +25.9% at 16 shards on macOS and +4.2% on Linux; measure before you turn it on. A shard this node follows ignores it |
| `--wal-segment-bytes` | `WAGON_WAL_SEGMENT_BYTES` | built-in | where the log rolls to a new segment. A checkpoint retires whole closed segments and never the active one, so this is also the floor on how much log an index holds however often it snapshots |
| `--writer-threads` | `WAGON_WRITER_THREADS` | `2` | higher = more parallel indexing, but each thread seals a segment of its own at every commit, so more to merge. `0` = one per core. On a sharded index this is the budget for the whole index, divided between its shards |
| `--writer-heap-mb` | `WAGON_WRITER_HEAP_MB` | `0` (= 128 MB) | the indexing buffer **per shard**, divided across that shard's threads — unlike `--writer-threads`, it is *not* divided between shards, so eight shards at 2048 MB hold 16 GB. Too small for the thread count is raised, not refused; over 4 GB a thread is refused when the index is created |
| `--write-streams` | `WAGON_WRITE_STREAMS` | `1` | higher = writes stop queueing behind one lock. Part of the on-disk layout: it cannot be changed on an index that has data, and it is not available with `--kafka-brokers`, because a replicated index has one log. See [docs/throughput.md](throughput.md) |
| `--search-threads` | `WAGON_SEARCH_THREADS` | `1` | threads one search may spread its segments across. `1` gives each query one core and lets the box's throughput come from answering many at once; higher cuts one query's latency at the expense of cores other queries would have used. `0` = one per core |
| `--search-timeout-ms` | `WAGON_SEARCH_TIMEOUT_MS` | `5000` | deadline for a search that sets no `timeout_ms` |
| `--cursor-secret` | `WAGON_CURSOR_SECRET` | unset | key that search cursors are signed with. Unset means a process-local key, so a restart invalidates outstanding cursors — and two nodes serving one index reject each other's |


### The commit interval is a floor

`--commit-interval-ms` says how often the server *may* commit, not how often
it will. A commit is due when that interval has passed **and** at least four
times the recent commit cost has passed with it, up to a ceiling of 32 times
the configured interval. The cost is smoothed, so one commit that was slow
for reasons of its own --- a loaded machine, a cold cache, a neighbour's
fsync --- moves the cadence by a fraction of its excess rather than all of
it, and a slow minute does not become a slow hour.

This matters only once commits become expensive, which means once the index
is large. A commit's cost grows with index size and segment count; the
configured interval does not. Left alone, a fixed cadence eventually asks for
more commits per second than the index can finish, and since a commit holds
every writer of its shard shut for its whole duration, ingestion gets
whatever is left. Measured at forty million documents, that was writes
falling from 19,200 a second to about 66, with the server committing four
times a second on a machine that was otherwise idle --- 1.1 TB of disk free
and 147% CPU of a possible 3,200%. See [scale-testing.md](scale-testing.md).

Four parts waiting to one part committing bounds a commit's share of the
clock at a fifth, up to the point where the ceiling binds; past that the
cadence stops stretching and the share is allowed to rise, because at that
extreme what is worth bounding is how long a write waits to become visible.
Below a few million documents a commit costs far less than a quarter of the
interval, so the rule does not bind at all and the cadence is exactly what
you configured.

**This is worth having on its own, and it was not the stall.** It was
written against a measured 49% commit duty cycle, and taking that to 20% is
worth about 1.6x. The collapse it was found in was 291x, and its cause turned
out to be the bounded document store scanning a shard on every write past its
cap --- fixed separately. See
[#47](https://github.com/wagonse/wagon/issues/47) and
[scale-testing.md](scale-testing.md).

**What it costs you:** when commits are expensive, writes take longer to
become searchable, because they are committed less often. That is the trade,
and it is the right way round --- a slower refresh beats an index that stops
accepting writes.

**What it does not touch:** an explicit `POST /{index}/_refresh` commits
immediately, whatever the cadence says. A caller who asks for visibility now
still gets it.

#### More than one node

| Flag | Env | Default | What it costs you |
|---|---|---|---|
| `--node-id` | `WAGON_NODE_ID` | the hostname | this node's name. It says which shards of a distributed index this node holds — the ones whose entry in `shard_nodes` is this string — and breaks the tie between two nodes promoted at the same log offset. In a StatefulSet the hostname is the pod name, which differs between replicas and survives a restart, so the default is usually right; set it deliberately if it is not unique |
| `--peer` | `WAGON_PEERS` | none | `--peer b=http://10.0.0.2:9200`, repeatable. Every node a distributed index names must be here, and that is checked when the index opens rather than at the first request that needs it: a placement pointing at a node nobody configured is a deployment mistake, and finding it at boot is cheaper than finding it in traffic |
| `--kafka-brokers` | `WAGON_KAFKA_BROKERS` | unset | puts the write log on a shared broker instead of this machine's disk. Unset is standalone: durable, but not replicable this way, because a second node would have no way to see this one's writes |
| `--kafka-topic-prefix` | `WAGON_KAFKA_TOPIC_PREFIX` | `wagon` | the topic for an index is `{prefix}.{index}`. Each must exist with **exactly one partition**: records in different partitions have no order relative to each other, and replicas would diverge without reporting anything |
| `--follower` | `WAGON_FOLLOWER` | `false` | serve reads, follow the log, refuse writes. Not a degraded leader: exactly one node per index appends, however many are running. Needs `--kafka-brokers`, and saying otherwise is refused at startup |

#### Who may call, and over what

| Flag | Env | Default | What it costs you |
|---|---|---|---|
| `--auth-file` | `WAGON_AUTH_FILE` | unset | JSON file of users, API keys and roles. **Unset authenticates nobody and permits everything**, which is what a laptop wants and what no exposed port does. With it, every request needs credentials some role permits — except `/healthz` and `/readyz`, which answer either way, because a probe cannot present any and a 401 there takes the pod down. Build one with `wagond hash-password` and `wagond generate-api-key` |
| `--anonymous-role` | `WAGON_ANONYMOUS_ROLES` | none | give unauthenticated requests this role, repeatable. The usual use is a read-only role for a dashboard that cannot hold a secret. Needs `--auth-file`: without one every request is already permitted everything, and naming a role here would read as a restriction and impose none |
| `--tls-cert` | `WAGON_TLS_CERT` | unset | PEM certificate chain to serve HTTPS with. Needs `--tls-key` |
| `--tls-key` | `WAGON_TLS_KEY` | unset | PEM private key, PKCS#8, PKCS#1 or SEC1. Both files are read and validated at startup, so a wrong path or a key that does not match the certificate stops the server rather than failing every connection later |
| `--tls-client-ca` | `WAGON_TLS_CLIENT_CA` | unset | PEM bundle of the certificate authorities allowed to issue client certificates. Turns on mTLS: the handshake refuses a client whose certificate none of them signed. Needs `--tls-cert`. Unset, there is no client authentication, which is the default every earlier release had |
| `--tls-client-auth` | `WAGON_TLS_CLIENT_AUTH` | `required` | `required`, or `optional` to verify a certificate when one is offered and still admit a client with none — for rolling mTLS out across a fleet. Only meaningful with `--tls-client-ca` |
| `--audit-log` | `WAGON_AUDIT_LOG` | unset | write one JSON line per authorization decision to this file — principal, privilege, index, allow or deny, time — or to stdout with `-`. Its own sink, because the ordinary log's filter can be changed at runtime by a request. Costs about 6 µs a request. Needs `--auth-file` |

#### What one request may cost

| Flag | Env | Default | What it costs you |
|---|---|---|---|
| `--rate-limit-rps` | `WAGON_RATE_LIMIT_RPS` | `0` | requests a second per caller. **`0` is off**, and is the default, because the right number depends entirely on the deployment and one that guessed wrong would turn a working cluster into one returning 429 after an upgrade. A caller is the authenticated user or API key, not the address — behind a load balancer every request arrives from one address. With no credentials file there are no identities and the address is used |
| `--rate-limit-burst` | `WAGON_RATE_LIMIT_BURST` | one second's worth | how many requests a caller may make at once after being idle |
| `--max-search-size` | `WAGON_MAX_SEARCH_SIZE` | `10000` | hits one search may return, and how far `from` may skip. Deep paging collects the whole prefix to throw it away; a cursor does not |
| `--max-clauses` | `WAGON_MAX_CLAUSES` | `1024` | leaf clauses in one query. Lucene stops at the same number |
| `--max-agg-buckets` | `WAGON_MAX_AGG_BUCKETS` | `65536` | buckets one set of aggregations may produce. Elasticsearch's number |
| `--no-cost-limits` | `WAGON_NO_COST_LIMITS` | `false` | turn off **every** per-request cost limit, including the ones with no flag of their own — nesting depth, `terms` values, inner hits, pattern length, sort keys. For a single-tenant deployment that would rather have the query than the ceiling. The limits exist because the alternative to refusing an enormous request is an out-of-memory kill that takes every other request on the node with it |

The three flags above cover the limits worth moving from the command line.
The rest are in `crates/wagon-core/src/limits.rs`, with the reasoning for where
each one sits.

#### Demo and dashboard

| Flag | Env | Default | What it costs you |
|---|---|---|---|
| `--seed` | `WAGON_SEED` | unset | a JSON corpus loaded at boot, so `docker run` gives a working demo |
| `--seed-index` | `WAGON_SEED_INDEX` | unset | which index a bare-array seed file loads into. Not needed for a seed file that declares its own schemas, nor when exactly one index exists |
| `--dashboard` | `WAGON_DASHBOARD` | `true` | serve the web dashboard at `/`. The API is unaffected either way: it stays under `/v1`, `/healthz`, `/readyz`, `/metrics` |
| `--dashboard-dir` | `WAGON_DASHBOARD_DIR` | `./dashboard` | where its static assets are. A missing directory is not fatal: the server explains itself at `/` and keeps serving the API |

`wagond` also has two subcommands that do not start a server:
`wagond hash-password` and `wagond generate-api-key`, for building a credentials
file. Both read the password from standard input rather than an argument,
because an argument is visible in `ps` to every user on the machine and lands
in the shell history.

---

## Running with Helm

```sh
helm install wagon deploy/helm/wagon \
  --namespace search --create-namespace \
  --set persistence.size=100Gi \
  --set persistence.storageClass=gp3
```

Chart at `deploy/helm/wagon`. `helm lint deploy/helm/wagon` and
`helm template deploy/helm/wagon` before anything else.

The image tag comes from the chart's `appVersion` unless you set
`image.tag`, so a plain install runs the wagond the chart shipped with.
`helm template deploy/helm/wagon | grep image:` tells you which one before
you install it.


### What it creates

| Object | Why |
|---|---|
| StatefulSet with `volumeClaimTemplates` | each replica keeps a local full copy, its WAL and its snapshots. A stable volume turns a pod restart into a short replay instead of a rebuild from the start of the log |
| Service (ClusterIP) | client-facing. Round-robin is correct — every ready replica holds everything |
| Service (headless) | stable per-pod DNS, with `publishNotReadyAddresses: true` so you can reach a replaying replica's `/metrics` |
| ConfigMap | the effective config, for humans, plus an optional seed corpus |
| ServiceAccount | no RBAC, no token mounted. wagond never calls the Kubernetes API |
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
still pointing at the pod sees `/readyz` go red. Then the listeners close, and
requests that are running have up to 30 seconds to finish. What is left of the
grace period gives the writer time to finish an in-flight commit and write a final snapshot.

Too short a grace period is **not data loss** — the WAL is already on disk, and
the replica replays on the way back up. It just makes the next start slower.

### PodDisruptionBudget

The chart creates one **only when replicas > 1**. At one replica,
`minAvailable: 1` means no voluntary eviction can ever succeed, so every node
drain hangs until a human notices and deletes the PDB. A single-replica Wagon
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
| `replicaCount` | `1` | more than one is only correct with a shared log (`replication.enabled` and `replication.brokers`) or an index whose `shard_nodes` place its shards deliberately. Several independent copies each taking their own writes will diverge |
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

Installing happens in two steps, and both are needed. The first installs the
**controller** and nothing else — it creates no cluster, so on its own it
leaves a healthy operator with nothing to reconcile and nothing you can call.
The second applies a `WagonCluster`, which is what makes the StatefulSet and
its two Services exist.

From a published release:

```sh
kubectl apply -f https://github.com/wagonse/wagon/releases/latest/download/operator.yaml
kubectl apply -f https://github.com/wagonse/wagon/releases/latest/download/wagoncluster-minimal.yaml
kubectl -n search get wagoncluster,sts,svc
```

Or from a clone, to run what is in your working tree:

```sh
kubectl apply -k operator
kubectl apply -f operator/examples/wagoncluster-minimal.yaml
kubectl -n search get wagoncluster,sts,svc
```

Each example carries its own `search` namespace, so there is nothing to
create first. Before 1.6.7 they did not: every example set
`metadata.namespace: search`, nothing created it, and the second command
above answered `Error from server (NotFound): namespaces "search" not found`.
If you are following an older copy of these docs, run
`kubectl create namespace search` first.

### What you should see

After the first command, the operator is running and the cluster is
deliberately empty — this is not a failed install:

```console
$ kubectl -n wagon-system get deploy
NAME            READY   UP-TO-DATE   AVAILABLE   AGE
wagon-operator  2/2     2            2           10s

$ kubectl get wagonclusters -A
No resources found

$ kubectl get svc -n wagon-system
No resources found in wagon-system namespace.
```

That last line is the one that makes people think the install failed. It is
correct: the operator does not serve traffic, so it has no Service of its own.

After the second, a cluster appears and settles into `Ready`. Give it a
moment: the StatefulSet has to pull an image and pass a readiness probe
before the phase changes.

```console
$ kubectl -n search get wagoncluster,sts,svc
NAME                         DESIRED   READY   PHASE   AGE
wagoncluster.wagon.sh/demo   1         1       Ready   21s

NAME                    READY   AGE
statefulset.apps/demo   1/1     20s

NAME                    TYPE        CLUSTER-IP     EXTERNAL-IP   PORT(S)    AGE
service/demo            ClusterIP   10.96.35.219   <none>        8080/TCP   20s
service/demo-headless   ClusterIP   None           <none>        8080/TCP   20s
```

Two Services is correct: the ClusterIP one is what you send searches to, and
the headless one gives each replica a stable DNS name so they can find each
other. If the phase stays `Pending`, `kubectl -n search describe wagoncluster
demo` carries the conditions saying why, and the usual answer is that no
PersistentVolume could be bound.

### Chart or operator?

| | Helm | Operator |
|---|---|---|
| Install | `helm install` | CRD + Deployment, then a `WagonCluster` per instance |
| Config drift | corrected on the next `helm upgrade` | corrected continuously, by server-side apply |
| Status | `kubectl get sts` | `kubectl get wagoncluster`, with phase and conditions |
| Many instances | one release each | one CR each, one controller |
| Maturity | ships every object the chart needs | no webhook or CEL validation, and no model of shards or placement — see its README |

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
starts empty. What it can be rebuilt from is a backup in a repository, or a
shared log it can replay, or a volume snapshot — and if none of those is set up,
nothing. That is the single biggest reason `replicas: 1` on a local disk with
no repository is not a production posture, and why
[backup](#backup-and-restore) matters now rather than later.

### You scale out

`spec.replicas` or `replicaCount` goes up. The StatefulSet creates another pod
with its own PVC. It restores and replays and then starts serving. Nothing
moves off the existing replicas, nothing is rebalanced, no handover happens.
Expect minutes.

A new replica only sees writes that reach it. With `--kafka-brokers` it
replays the shared log and catches up on its own; without one, it sees only
what is sent to it directly, and several such replicas diverge.

### You scale in

Removed replicas take nothing with them that the others do not already have.
The PVCs are **retained** by default (`persistence.retentionPolicy.whenScaled:
Retain`), so scaling back out reuses a warm volume instead of replaying from
scratch. Delete them deliberately when you are sure.

### You upgrade

Bump `image.tag` (Helm) or `spec.version` (operator). The StatefulSet rolls
pods one at a time, newest ordinal first; each one drains, writes a final
snapshot, restarts on the new image, restores, replays and rejoins.

With one replica, that is a full outage for the length of one restart, and the
only way around it is a second copy to roll through: replicas behind a shared
log, or a shard placement where another node holds a copy. With a shared log,
pod 0 leads and is replaced last, so writes fail for the length of that one
restart — nothing promotes a follower in the meantime. Plan the window either
way.

Check the release notes for a snapshot format change before upgrading. A new
binary that cannot read the old snapshot will replay the whole log instead, if
it can read that — and if it cannot, you are restoring from backup.

### Moving from Kaus

Wagon was called Kaus, and `wagond` was `kausd`, up to 1.7.0. The formats on
disk did not change, so this is a change of names and not a migration. Take a
backup first all the same.

**A binary.** Point `wagond` at the data directory you have. `KAUS_*` variables
are still read, with a warning that lists them.

**Docker.** The data directory in the image moved. Mount the same volume at the
new path:

```bash
docker run -v my-data:/var/lib/wagon -p 8080:8080 ghcr.io/wagonse/wagond:2.0.0
```

A server that finds data only at `/var/lib/kaus` exits and says so.

The images up to 1.7.0 moved with the organization. They are pulled from
`ghcr.io/wagonse/kausd` and `ghcr.io/wagonse/kaus-operator` now, and the old
`ghcr.io/kaus-search/` address is refused, so a deployment that still names it
fails the next time a node has to pull.

**Helm.** Labels in a StatefulSet's selector cannot be edited, and the chart's
name is one of them, so `helm upgrade` from the `kaus` chart fails. Register a
[repository](#repositories-backups-and-restores), back up, install the `wagon`
chart as a new release, and restore into it.

**The operator.** `KausCluster` objects are invisible to it: the kind is
`WagonCluster` in the group `wagon.sh`. Back up, create the `WagonCluster`,
restore into it, and delete the old cluster once you have checked the new one.
`KAUS_*` names in `config.extraEnv` are read as `WAGON_*`.

**A shared Kafka log.** Topics are `{prefix}.{index}` and the default prefix
changed with the name. Set `--kafka-topic-prefix kaus` (`topicPrefix: kaus` in
a `WagonCluster`) to keep the topics you have.

**Dashboards and alerts.** Every metric is `wagon_*` where it was `kaus_*`.

**Going back.** 1.7.0 opens a directory that 2.0.0 has written to, and finds the
same documents, but reports version numbers in the billions for those written or
replayed since. Restoring the backup avoids that.

### A config value changes

Both the chart and the operator render `WAGON_*` as explicit `env` entries and
stamp a hash of the ConfigMap onto the pod template, so a config change rolls
the pods. It is not possible to change the config and have it quietly not take
effect until some unrelated restart.

---

## Backup and restore

There are two things called a snapshot here and it is worth keeping them apart.
A **snapshot** is wagond's own periodic checkpoint, written into the local data
directory, and it is what a restart replays from. A **backup** is a copy of one
pushed into a registered repository, which may be a filesystem or an S3 bucket,
and it is what survives the volume.

### Repositories, backups and restores

```sh
# Register a repository once. S3 credentials come from the environment
# (AWS_ACCESS_KEY_ID and friends); the API refuses them in the body, because
# GET /v1/_snapshot hands the registry's contents to anyone who may read it.
curl -XPUT localhost:8080/v1/_snapshot/backups \
  -H 'content-type: application/json' \
  -d '{"type":"s3","settings":{"bucket":"my-bucket","base_path":"wagon"}}'

# Back every index up under a name.
curl -XPUT localhost:8080/v1/_snapshot/backups/nightly-2026-12-14

# Describe that one backup: which indices it holds.
curl -s localhost:8080/v1/_snapshot/backups/nightly-2026-12-14

# Every backup in the repository.
curl -s localhost:8080/v1/_snapshot/backups/_all

# Restore, optionally naming indices.
curl -XPOST localhost:8080/v1/_snapshot/backups/nightly-2026-12-14/_restore \
  -H 'content-type: application/json' -d '{"indices":["posts"]}'
```

Both the backup and the restore span the cluster from that one call. A node can
only back up the shards it holds, so the node you ask passes the request to
every peer, one hop, and a node asked by a peer handles its own shards and
stops. A backup that could not reach a node fails the whole call: a backup
quietly missing a shard is discovered when it is restored, which is the worst
moment to discover it.

Three things to know before you plan around this:

- **A restore will not restore over an index that already exists.** It refuses
  and says so. Replacing the files an index is serving from means quiescing it,
  swapping them and reopening it, and getting that wrong costs data rather than
  uptime; creating an index is a problem every boot has already solved. So
  rolling an index back is two steps — restore under another name and move the
  alias, or delete the index and restore — and you can see the state at each
  point.
- **There is no `wagonctl restore`.** Restoring is the HTTP call above.
- **Nothing prunes a repository**, and `retain` on one is refused rather than
  quietly ignored. Two things would have to be true for it to work, and they
  pull against each other: a backup's name is written by whoever took it, so
  listing names in order gives age order for generated ids and nothing at all
  for `before-upgrade` and `pre-migration`; and ordering by timestamp instead
  means every node deciding independently which backup is oldest, where one
  disagreement leaves a backup that lists as present and restores with a gap.
  `--snapshot-retain` bounds the local snapshots inside the data directory,
  where the ids *are* generated and one node owns them. Expire old backups with
  whatever expires objects in your bucket, or delete them with
  `DELETE /v1/_snapshot/{repo}/{name}`.

### Volume snapshots (still worth having)

Use your CSI driver's `VolumeSnapshot`, or whatever your cloud provider offers
for the underlying disk:

```sh
kubectl -n search apply -f - <<'EOF'
apiVersion: snapshot.storage.k8s.io/v1
kind: VolumeSnapshot
metadata:
  name: wagon-data-0-backup
spec:
  volumeSnapshotClassName: csi-snapshot-class
  source:
    persistentVolumeClaimName: data-wagon-0
EOF
```

A crash-consistent volume snapshot is fine: the data directory is exactly what
wagond recovers from after an unclean stop, and recovery is the normal path, not
an exceptional one. For a clean snapshot, scale to zero first — it is a
single-replica deployment anyway, so the outage is the same either way.

### Copying the data directory out

```sh
kubectl -n search exec wagon-0 -- tar -cf - -C /var/lib/wagon . > wagon-backup.tar
```

This needs `tar` inside the image. The shipped runtime image has it (it is
Debian-slim); a distroless variant would not, and `kubectl cp` would not work
there either.

### Restoring a volume

This is the path for getting a machine back, as opposed to getting an index
back — for that, use the restore call above.

1. Scale to zero: `kubectl -n search scale statefulset wagon --replicas=0`.
2. Restore the PVC from the snapshot, or create a new PVC from it and name it
   `data-<statefulset>-0` so the StatefulSet adopts it.
3. Scale back up. wagond restores the snapshot inside the data directory and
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
  write-ahead log and the snapshot are most of a Wagon data directory, not the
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

- More than one copy of anything you cannot lose: a shared ordered log
  (`--kafka-brokers`), or an index whose `shard_nodes` give each shard a second
  node. A single replica on a single volume is a single point of failure with a
  restart-time RTO and a snapshot-interval RPO.
- A plan for the node that does not come back. Reads fail over on their own;
  writes to the shards it led are refused until someone changes the placement,
  and nobody is woken up by that unless you wire an alert to it.
- Authentication and TLS actually switched on — `--auth-file`, `--tls-cert`,
  `--tls-key`. They exist; unset, the port is open to anything that can reach
  it. `--audit-log` if you will ever have to answer who read what, and
  `--tls-client-ca` if the clients are yours and can hold a certificate.
- A rate limit and the cost limits left on. `--rate-limit-rps` defaults to off,
  and `--no-cost-limits` is an easy flag to copy from a laptop configuration.
- A registered repository, backups on a schedule, and a documented, tested
  restore drill. A backup you have never restored is a hypothesis.
- Load testing against your real corpus to size `persistence.size`,
  `resources`, `commitIntervalMs` and `snapshotIntervalS` — the defaults here
  are reasonable starting points, not measurements.
- Dashboards and the alerts above, wired up before the first production write.
