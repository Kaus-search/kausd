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

## v0.1: what is not built

Be clear about this before deploying anything:

- **Nothing elects a leader.** Replica 0 leads because of its ordinal, and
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
- **`spec.indices` is materialised, not reconciled.** The operator writes each
  declared schema into the cluster's ConfigMap at `indices/<name>.json` and
  mounts it at `/etc/kaus/indices/`. It does not call
  `PUT /v1/indices/{index}`; creating the indices is still your job.
- **`status.lastSnapshot` is never populated.** kausd does not yet report
  snapshot progress in a form the operator can read. The field exists so that
  adding it later is not a breaking API change.
- **`spec.snapshot.retain` is rendered into the ConfigMap and nothing more.**
  The operator does not prune snapshots.
- **No leader election.** Run exactly one replica of the operator. Two would
  reconcile the same objects concurrently — server-side apply makes that
  harmless rather than corrupting, but it is pointless write amplification.
- **No health endpoint and no metrics.** The operator Deployment therefore has
  no probes. If it wedges, nothing notices. Do not paper over this with a TCP
  probe on a port that nothing listens on.
- **No webhook, no CEL validation, no defaulting admission.** Validation is
  whatever the CRD's structural schema gives you plus serde.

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
  indices:                       # materialised only, see above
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
  conditions:                    # Available, Progressing, ReplicationSupported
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

- Leader election, so more than one replica is safe.
- A health endpoint and probes on the operator Deployment.
- Operator metrics: reconcile count, duration, error rate, queue depth.
- Kubernetes Events on the `KausCluster`, so `kubectl describe` shows why
  something is stuck.
- Reconciling `spec.indices` through the kausd HTTP API, with a defined answer
  for "the declared schema differs from the live one".
- A validating webhook or CEL rules, so `replicas > 1` can be rejected outright
  while the shared log does not exist.
- `status.lastSnapshot`, once kausd exposes snapshot progress.
