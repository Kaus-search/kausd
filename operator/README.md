# kaus-operator

A Kubernetes operator for Kaus. It watches `KausCluster` resources and
reconciles each one into a ConfigMap, a ServiceAccount, two Services and a
StatefulSet.

It is a standalone cargo project, deliberately **not** a member of the engine
workspace: the root workspace globs `crates/*`, and `operator/Cargo.toml`
declares an empty `[workspace]` table to make that separation explicit. The
operator and the engine are built, versioned and released independently.

## What it does, and the one idea behind all of it

Every Kaus replica holds a **full copy** of all the data, built by replaying an
ordered write log with periodic snapshots. There is no sharding, no leader
election and no consensus. Replicas are interchangeable.

That single fact removes most of what an operator for a distributed database
would normally have to do:

| The usual operator job | Here |
|---|---|
| Decide shard placement | There are no shards |
| Elect or promote a primary | Every replica is equivalent |
| Rebalance data on scale-out | A new replica restores a snapshot and replays; nothing moves off the others |
| Drain a replica before removing it | A replica holds nothing the others do not; it can just go |
| Maintain quorum during an upgrade | There is no quorum |

So reconciliation is: render the objects, server-side apply them, read the
StatefulSet status, write `status` back. Scaling is `spec.replicas` →
`StatefulSet.spec.replicas` and nothing else. There is no shard logic in this
codebase because there is nothing for it to do.

## What is not built

Be clear about this before deploying anything:

- **Nothing elects a leader among the kausd replicas.** (The *operator* does
  elect a leader among its own replicas -- see "Leader election" below. These
  are unrelated, and conflating them is easy, so: this bullet is about which
  kausd pod accepts writes.) Replica 0 leads because of its ordinal, and
  nothing changes that. A rolling update replaces replica 0 last, so there is
  a window -- the length of one pod restart -- in which no node accepts
  writes. Writes **fail** during it.

  They are not silently dropped, and they are not taken by a second writer: a
  node that is not the leader refuses writes outright, and any event written
  under a superseded leadership is discarded by every applier that reads it,
  including the node that wrote it. So the failure mode is a write that
  returns an error, not two versions of the truth.

  Closing the window means promoting a follower before replica 0 goes down.
  That needs a `Lease` and a controller that watches the rollout, and it is
  not built. See "Rolling updates" below.
- **`spec.snapshot.retain` is rendered into the ConfigMap and nothing more.**
  The operator does not prune snapshots.
- **No webhook, no CEL validation, no defaulting admission.** Validation is
  whatever the CRD's structural schema gives you plus serde.
- **No Kubernetes Events.** Conditions say what is wrong now; nothing says
  when it started except the operator's own logs.

## Install

```sh
# CRD, namespace, ServiceAccount, RBAC and the operator Deployment.
kubectl apply -k operator
```

Or piecemeal:

```sh
kubectl apply -f operator/crds/kausclusters.kaus.sh.yaml
kubectl apply -f operator/deploy/namespace.yaml
kubectl apply -f operator/deploy/serviceaccount.yaml
kubectl apply -f operator/deploy/rbac.yaml
kubectl apply -f operator/deploy/deployment.yaml
```

To confine the operator to one namespace, add `--namespace <ns>` to the
Deployment's `args` and replace the ClusterRoleBinding in `deploy/rbac.yaml`
with a RoleBinding in that namespace. The ClusterRole itself is still needed
for the cluster-scoped CRD.

## Use

```sh
kubectl create namespace search
kubectl apply -f operator/examples/kauscluster-minimal.yaml

kubectl -n search get kausclusters
# NAME   DESIRED   READY   PHASE   AGE
# demo   1         1       Ready   2m

kubectl -n search describe kauscluster demo
```

Scale:

```sh
kubectl -n search patch kauscluster demo --type merge -p '{"spec":{"replicas":2}}'
```

That changes the StatefulSet's replica count. The new pod gets its own
PersistentVolume, restores the newest snapshot and replays the log from that
offset. Nothing is moved off the existing replica.

With `replication.enabled` the new pod is a follower and converges on the
leader's data. Without it, the operator refuses the spec: two replicas with
no shared log would diverge on the first write, with nothing in their data to
say they had.

## Rolling updates

A StatefulSet updates from the highest ordinal down, so the followers restart
first and replica 0 -- the leader -- last. That ordering is right by accident
rather than by design, and it is worth knowing what it buys and what it does
not.

What it buys: reads keep working throughout. A follower that restarts is one
of several, and the Service routes around it while it replays.

What it does not: the last step of every rollout takes the only writer down.
Writes fail from the moment replica 0 terminates until it is ready again.
That is a real outage for writers, bounded by one pod's startup -- which, on
a large index, is a snapshot restore plus a log replay rather than a process
start.

Two things make it survivable in the meantime. A `preStop` sleep lets
in-flight requests finish before the process goes away. And whatever is
sending the writes has to be able to retry, because during that window it
will get errors -- which is a lower bar than it sounds, since the index is
derived data and its source of truth is somewhere else.

The fix is promotion: make a follower the leader before replica 0 goes down,
so the window closes to the length of a promotion rather than a restart. The
fencing it needs already exists in the engine; the controller that drives it
does not.

Delete:

```sh
kubectl -n search delete kauscluster demo
```

Owner references mean the ConfigMap, Services, ServiceAccount and StatefulSet
are garbage-collected with it. The **PersistentVolumeClaims are not** — the
StatefulSet controller's default retention keeps them, and the operator has no
`delete` permission on anything. In a single-replica v0.1 deployment that
volume is the only copy of your data, so deleting it is a deliberate act:

```sh
kubectl -n search delete pvc -l app.kubernetes.io/instance=demo
```

## Indices

`spec.indices` is reconciled, not merely written down. On every pass the
operator renders each declared schema into the ConfigMap at
`indices/<name>.json` **and** sends `PUT /v1/indices/{name}` to each replica
that is serving.

Three things are worth knowing about how that is done.

**It goes to every replica, not just the leader.** Creating an index in kausd
is not an event on the write log: the engine writes `schemas/{name}.json` next
to the data and reads it back at boot. So an index created on replica 0 alone
does not reach the followers over the log, and until they next restore a
snapshot containing it they reject the replicated writes for it. Applying the
schema everywhere is the only thing that works.

**It is safe to repeat.** kausd answers an identical schema with 200 and does
no work: the comparison is in memory and writes nothing. The steady state is
one cheap `PUT` per index per replica per five minutes.

**A declared index that exists with a different schema stops there.** kausd
answers 409, because the schema describes documents that are already written
and changing it in place would be a guess about what they mean. The operator
does not delete and recreate the index to force it through. Deleting an index
on the strength of an edit to a YAML field is a total loss of data in response
to something that reads like a declaration of intent, and no amount of
convenience is worth that. Nor does it retry: a 409 is deterministic, and
hammering it on the error backoff would bury the operator's logs under a
problem only a human can fix.

What you get instead is a condition:

```sh
kubectl -n search describe kauscluster catalogue
# Conditions:
#   Type                 Status  Reason                Message
#   IndicesReconciled    False   IndexSchemaConflict   kausd refused 1 of 2 declared
#     index schemas: products (409): index products exists with a different schema. ...
```

Resolving it is a choice between three real options -- put the schema back,
declare the new one under a different index name, or delete the index knowing
what that costs -- and the operator is not in a position to pick one.

Replicas that are still replaying, or that the operator cannot reach, are
reported the same way with `ReplicasNotReady` or `ReplicasUnreachable`, and
those *do* retry, on a one-minute cadence, because they usually fix
themselves.

This needs network reachability from the operator's pod to port 8080 on the
kausd pods. If you run NetworkPolicies, allow it; the symptom if you do not is
a permanent `ReplicasUnreachable`.

## Snapshots

`status.lastSnapshot` is populated, with a narrow meaning that is worth
reading literally: **the last snapshot the operator knows about**.

kausd takes its own periodic snapshots on `config.snapshotIntervalS` and tells
nobody — there is no endpoint that reports the newest one. The only snapshots
the operator hears about are the ones it asks for, and it asks for exactly
one: immediately before a change that will roll the pods.

That moment is the one kausd's own timer cannot know about. A restart costs a
snapshot restore plus a replay of everything written since, so taking a
snapshot first is the difference between a rollout measured in seconds and one
measured in minutes. The operator detects it by comparing the live pod
template's image and `kaus.sh/config-hash` annotation with the ones it is
about to apply; scaling and steady-state passes are not rollouts and do not
snapshot.

A failed or slow snapshot never blocks the rollout. It is logged, counted in
`kaus_operator_snapshot_failed_total`, and the apply goes ahead — otherwise a
broken snapshot path could block the upgrade that fixes the snapshot path.

The consequence: a cluster snapshotting perfectly well every five minutes can
show a `lastSnapshot` from whenever it was last upgraded. **Do not alert on
its age.** Making it mean "the last snapshot" needs kausd to expose that,
which is on the list at the bottom of this file.

## Leader election

The operator holds a `coordination.k8s.io/v1` Lease named `kaus-operator` in
its own namespace, renewed every 5s with a 15s duration, and only the holder
reconciles. `deploy/deployment.yaml` therefore runs two replicas with a
rolling update strategy.

The alternative considered was the blunt one: read our own Deployment at
startup and refuse to run if `replicas > 1`. It was rejected because it does
not detect the thing it claims to. Two operators fighting does not require a
Deployment scaled to two — it happens when the manifests are applied twice
under different names, when a rollout overlaps, and when a half-partitioned
node keeps running a pod the control plane has written off. A replica count
read once at startup sees none of those. It would buy a comforting error for
the one case people already get right and nothing for the three they do not.

What this is **not** is fencing. Nothing stops a paused-then-resumed process
from issuing one more write after its lease expired. That is acceptable here
for a specific reason: every write the operator makes is a server-side apply
of an object rendered deterministically from the spec, plus a status patch, so
a straggler writes the same bytes the new leader is writing. The failure mode
is a redundant write, not a divergent one. That argument stops holding the
moment one of the operator's writes is not a deterministic function of the
spec, and whoever adds such a write owns making this real.

Losing the lease exits the process. The interesting reason to lose one is that
the API server stopped answering, and a controller that cannot reach the API
server has nothing useful to do; exiting is also the only way to be sure no
half-finished reconcile is still in flight. Kubernetes restarts the container
and it contends again from a clean state.

`--no-leader-election` exists for running against a cluster from a laptop,
where taking the production lease would stop the real operator working. Do not
set it on more than one in-cluster replica.

## The operator's own health and metrics

The operator serves on `:9090` (`--probe-addr`, `KAUS_OPERATOR_PROBE_ADDR`):

| Path | What it says |
|---|---|
| `/healthz` | 200 from the moment the listener is up. Touches nothing else — a liveness probe that depended on the Kubernetes API would turn an API outage into a cluster-wide restart loop |
| `/readyz` | 503 until the controller starts, 200 after. `{"started":true,"leader":false}` |
| `/metrics` | Prometheus text |

`/readyz` is deliberately **not** gated on holding the Lease. A standby
replica contending correctly is doing its job, and marking it NotReady for the
life of the deployment would make a healthy pair look half-broken. Which
replica is working is in the body and in `kaus_operator_leader`.

The metrics, all `kaus_operator_`-prefixed:

| Metric | |
|---|---|
| `reconcile_total`, `reconcile_errors_total` | passes, and passes that failed |
| `reconcile_duration_ms_total` | divide by `reconcile_total` for the mean. There is no histogram; see the list at the bottom |
| `index_applied_total`, `index_created_total`, `index_refused_total` | the index pass. A rising `index_refused_total` is a schema conflict nobody has resolved |
| `snapshot_triggered_total`, `snapshot_failed_total` | pre-rollout snapshots |
| `leader` | 1 on the replica holding the Lease |
| `up` | 1 once the controller has started |

## The CRD

Group `kaus.sh`, version `v1alpha1`, kind `KausCluster`, namespaced,
short name `kaus`, with a `status` subresource.

```yaml
spec:
  replicas: 1                    # full copies. Not shards.
  image: ghcr.io/kaus-search/kausd
  version: "0.1.0"               # image tag
  imagePullPolicy: IfNotPresent
  storage:
    size: 20Gi
    className: gp3               # omit for the cluster default
  resources: {}                  # a verbatim core/v1 ResourceRequirements
  config:
    commitIntervalMs: 1000       # --commit-interval-ms
    snapshotIntervalS: 300       # --snapshot-interval-s
    walSync: interval            # always | interval | never
    logLevel: info               # --log-level
    logFormat: json              # text | json
    searchTimeoutMs: 5000        # --search-timeout-ms
    shutdownGraceMs: 5000        # --shutdown-grace-ms
    extraEnv: {}                 # raw env, applied last, wins
  indices:                       # created on every replica, see above
    - name: products
      schema: '{"name":"products","fields":[]}'
  snapshot:
    enabled: true                # false renders snapshotIntervalS as 0
    intervalSeconds: 900         # overrides config.snapshotIntervalS
    retain: 3                    # recorded, not enforced
  scheduling:
    nodeSelector: {}
    tolerations: []
    requireNodeAntiAffinity: false   # true = required, pods may stay Pending
    topologyKey: kubernetes.io/hostname
  labels: {}                     # extra labels on every generated object

status:
  replicas: 1
  readyReplicas: 1
  phase: Ready                   # Pending | Progressing | Degraded | Ready
  observedGeneration: 3
  lastSnapshot: "2026-12-11T11:58:02Z"   # the last one the OPERATOR asked for
  conditions:                    # Available, Progressing,
                                 # ReplicationConfigured, IndicesReconciled
    - type: Available
      status: "True"
      reason: ReplicasReady
      message: 1/1 full copies are serving
      lastTransitionTime: "2026-12-11T12:00:00Z"
```

`indices[].schema` is a JSON **string**, not an embedded object. Kubernetes
requires structural schemas; an open-ended object would need
`x-kubernetes-preserve-unknown-fields`, which turns validation off entirely. A
string round-trips exactly and is validated by kausd when the schema is
actually applied.

## What the operator generates

For a `KausCluster` named `demo` in namespace `search`:

| Object | Name | Notes |
|---|---|---|
| ConfigMap | `demo-config` | `kaus.env` (effective config, for humans), `snapshot.retain`, `index.<name>.json` per declared index |
| ServiceAccount | `demo` | No RBAC; `automountServiceAccountToken: false`. kausd never calls the Kubernetes API |
| Service | `demo` | ClusterIP. Any ready replica answers any query |
| Service | `demo-headless` | Per-pod DNS, `publishNotReadyAddresses: true` so a replaying replica is still reachable for `/metrics` |
| StatefulSet | `demo` | `podManagementPolicy: Parallel`, one `volumeClaimTemplate` named `data` |

Probe wiring on the StatefulSet, which is the part most worth understanding:

- `startupProbe` → `/readyz`, period 10s, failureThreshold 60. This absorbs the
  cold start: restoring a snapshot and replaying the log can take minutes.
- `readinessProbe` → `/readyz`, period 5s, failureThreshold 6. Sharp, because
  startup is handled above.
- `livenessProbe` → `/healthz`, never `/readyz`. A replica that is still
  replaying is alive and deliberately not ready; restarting it would restart it
  forever.
- `preStop` → a 10s `sleep` handler (not `exec sh -c sleep`: the runtime image
  has no shell), plus `terminationGracePeriodSeconds: 120` for the final commit
  and snapshot.

The operator's own Deployment has the matching pair against its own `:9090` —
`livenessProbe` on `/healthz`, `readinessProbe` on `/readyz`. See "The
operator's own health and metrics" above.

## Build and develop

```sh
cd operator
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR=/tmp/kaus-target-op

cargo build
cargo test
cargo clippy --all-targets -- -D warnings
```

Regenerate the CRD after any change to `src/crd.rs` — the file in `crds/` is
generated, and CI should fail if it is stale:

```sh
cargo run -- --emit-crd > crds/kausclusters.kaus.sh.yaml
git diff --exit-code crds/     # must be clean
```

Run it against your current kubeconfig context:

```sh
cargo run -- --namespace search --log-format text --log-level debug
```

Build the image (its own context, not the repo root):

```sh
docker build -t ghcr.io/kaus-search/kaus-operator:0.1.0 operator/
```

## Dependencies

`kube` 5.2.0 and `k8s-openapi` 0.29.0 — a matched pair; kube 5.2.0 declares
`k8s-openapi = "^0.29.0"`. Exactly one `v1_3x` feature may be enabled on
k8s-openapi; this project uses `v1_33`, the earliest 0.29 supports, because the
generated types talk happily to newer API servers too. `schemars` 1.x, which is
what both `kube-derive` and `k8s-openapi`'s `schemars` feature expect.

Pinned with `=5.2.0` rather than `5.2` on purpose: this is a binary with a
committed lockfile, and an operator silently picking up a new minor of its
Kubernetes client on a rebuild is not a trade worth making.

## Before this is production-ready

- Kubernetes Events on the `KausCluster`, so `kubectl describe` shows when
  something started being stuck, not only that it is.
- A validating webhook or CEL rules, so `replicas > 1` can be rejected outright
  while the shared log does not exist.
- A way to read the newest snapshot out of kausd, so `status.lastSnapshot`
  can mean "the last snapshot" rather than "the last one the operator asked
  for". See "Snapshots" above.
- Snapshot pruning, or an acknowledgement that `spec.snapshot.retain` is
  kausd's job and the field belongs in `config`.
- Promotion during a rollout, so writes do not fail while replica 0 restarts.
  The fencing exists in the engine; the controller that drives it does not.
- A reconcile-duration histogram. There is a `_sum`/`_count` pair, which gives
  you the mean and nothing about the tail.
