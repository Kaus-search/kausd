# wagon-operator

A Kubernetes operator for Wagon. It watches `WagonCluster` resources and
reconciles each one into a ConfigMap, a ServiceAccount, two Services and a
StatefulSet.

It is a standalone cargo project, deliberately **not** a member of the engine
workspace: the root workspace globs `crates/*`, and `operator/Cargo.toml`
declares an empty `[workspace]` table to make that separation explicit. The
operator and the engine are built, versioned and released independently.

## What it does, and the one idea behind all of it

Every Wagon replica holds a **full copy** of all the data, built by replaying an
ordered write log with periodic snapshots. There is no election and no
consensus inside the engine: a node leads a shard because an index's schema
names it first, and that is the whole of it.

That removes most of what an operator for a distributed database would
normally have to do:

| The usual operator job | Here |
|---|---|
| Decide shard placement | An index's own schema carries it; the operator does not move data |
| Elect or promote a primary | Only when a shard's leader is **gone**, only if you opt in — see "Failover" |
| Rebalance data on scale-out | A new replica restores a snapshot and replays; nothing moves off the others |
| Drain a replica before removing it | A replica holds nothing the others do not; it can just go |
| Maintain quorum during an upgrade | There is no quorum |

So reconciliation is: render the objects, server-side apply them, read the
StatefulSet status, write `status` back. Scaling is `spec.replicas` →
`StatefulSet.spec.replicas` and nothing else; nothing is rebalanced and no
data is moved, ever.

### Two things called "leader"

They are unrelated and conflating them is the easiest mistake to make here.

- The **write-log leader** is replica 0, because of its ordinal. This is what
  `replication.enabled` is about: replica 0 appends to the shared Kafka log
  and the others follow it. Nothing in this operator changes it, and the
  rollout write window described below is its consequence.
- The **leader of a shard** is whichever node an index's `shard_nodes` names
  first for that shard. Writes for that shard go there; the other copies
  follow. This one the operator *can* change, when the node holding it is
  gone and you have opted in. See "Failover".

## What is not built

Be clear about this before deploying anything:

- **Nothing elects a leader among the wagond replicas.** (The *operator* does
  elect a leader among its own replicas -- see "Leader election" below. These
  are unrelated, and conflating them is easy, so: this bullet is about which
  wagond pod accepts writes.) Replica 0 leads because of its ordinal, and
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
- **Kubernetes Events are emitted for failover and nothing else.** A
  promotion, a refusal to promote, and a shard with no live copy each get
  one. The rest of the operator still says what is wrong only in conditions
  and in its own logs.

## Install

```sh
# CRD, namespace, ServiceAccount, RBAC and the operator Deployment.
kubectl apply -f https://github.com/wagondb/wagondb/releases/latest/download/operator.yaml
```

That is one file holding the CRD, the `wagon-system` namespace, the
ServiceAccount, the RBAC and the Deployment, pinned to that release's image.

**It creates no WagonCluster**, so on its own it leaves a healthy operator
with nothing to reconcile: no StatefulSet, no Service, nothing to send a
query to. That is the install working, not failing. The second step is what
makes a cluster:

```sh
kubectl apply -f https://github.com/wagondb/wagondb/releases/latest/download/wagoncluster-minimal.yaml
kubectl -n search get wagoncluster,sts,svc
```

That example is published with each release, pinned to the same version as
the operator, and it brings its own `search` namespace. The other examples
in `operator/examples/` do too.

Before 1.6.7 this asset was never built, so the command above -- the one the
site has always shown -- answered 404 for every release published. CI now
fails if the site links a release asset the release does not produce.

From a clone, to install what is in your working tree rather than a release:

```bash
kubectl apply -k operator
```

Or piecemeal:

```sh
kubectl apply -f operator/crds/wagonclusters.wagon.sh.yaml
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
kubectl apply -f operator/examples/wagoncluster-minimal.yaml

kubectl -n search get wagonclusters
# NAME   DESIRED   READY   PHASE   AGE
# demo   1         1       Ready   2m

kubectl -n search describe wagoncluster demo
```

Scale:

```sh
kubectl -n search patch wagoncluster demo --type merge -p '{"spec":{"replicas":2}}'
```

That changes the StatefulSet's replica count. The new pod gets its own
PersistentVolume, restores the newest snapshot and replays the log from that
offset. Nothing is moved off the existing replica.

Above one replica it also changes `WAGON_PEERS`, so the existing pods roll to
learn the new pod's address. See "Peers".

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
kubectl -n search delete wagoncluster demo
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

**It goes to every replica, not just the leader.** Creating an index in wagond
is not an event on the write log: the engine writes `schemas/{name}.json` next
to the data and reads it back at boot. So an index created on replica 0 alone
does not reach the followers over the log, and until they next restore a
snapshot containing it they reject the replicated writes for it. Applying the
schema everywhere is the only thing that works.

**It is safe to repeat.** wagond answers an identical schema with 200 and does
no work: the comparison is in memory and writes nothing. The steady state is
one cheap `PUT` per index per replica per five minutes.

**A declared index that exists with a different schema stops there.** wagond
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
kubectl -n search describe wagoncluster catalogue
# Conditions:
#   Type                 Status  Reason                Message
#   IndicesReconciled    False   IndexSchemaConflict   wagond refused 1 of 2 declared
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
wagond pods. If you run NetworkPolicies, allow it; the symptom if you do not is
a permanent `ReplicasUnreachable`.

## Failover

**Off by default.** Turning it on lets the operator change which node leads a
shard when the node leading it has gone away:

```yaml
spec:
  failover:
    enabled: true
    gracePeriodSeconds: 120
```

### The problem it solves

An index can name several nodes per shard, the first of which leads it:

```json
{"name": "posts", "shards": 4, "routing_field": "tenant",
 "shard_nodes": [["demo-0","demo-1"], ["demo-0","demo-1"],
                 ["demo-1","demo-0"], ["demo-1","demo-0"]]}
```

Every write goes to the shard's leader, which ships it to the other copies
before answering the client. If `demo-0` dies, searches keep working — a copy
answers them — but **writes to shards 0 and 1 fail with 503 until a human
edits the placement**. `docs/replication.md` promises exactly that and no
more, and it is a deliberate non-promise: a replica that started taking
writes because it could not reach the leader would be a second leader, and
two leaders diverge. Choosing between them safely needs agreement among a
majority of nodes, and the engine has no component that provides one.

### Why the operator may do it when the engine may not

In Kubernetes that agreement already exists. The API server, over etcd, *is*
the majority. Three things follow from that and together they are the whole
safety argument:

1. **Only one operator decides.** This operator is leader-elected through a
   `Lease` (see "Leader election"), and the API server — not a convention —
   is what stops two of them holding it at once.
2. **The input comes from the same place as the mutual exclusion.** "This pod
   is gone" is the API server's judgement, recorded in the Pod's `Ready`
   condition, phase and deletion timestamp. It is not a probe the operator
   ran and not a timeout it observed.
3. **The engine still gets a veto.** The operator asks the chosen successor
   to promote itself; wagond answers 409 if it can still reach the current
   leader, and the operator never sends `force`. Promoting next to a live
   leader is the split-brain case, and the node being asked is closer to that
   question than the operator is.

**Outside Kubernetes, Wagon still has no automatic promotion, and nothing here
changes that.** This is not a consensus protocol that the engine gained; it
is the operator borrowing one that happened to be lying around.

### What it actually does

Once per reconcile, when enabled and when at least one declared index names
nodes:

1. **Reads the Pods** of this cluster and reduces each to three facts: the
   `Ready` condition and when it last changed, the phase, and whether there
   is a deletion timestamp.
2. **Decides who is gone.** A pod counts as gone when it has been un-Ready,
   or marked for deletion, for longer than `gracePeriodSeconds` — measured
   from the *earlier* of the two timestamps, so an eviction that follows a
   failure does not restart the clock at the moment things got worse. A pod
   being deleted is **not** treated as instantly dead: that is what every
   rolling update looks like, and a leadership change per `kubectl apply` is
   not failover, it is churn.
3. **Picks the successor deterministically**: the next copy in `shard_nodes`
   order that is itself Ready. Every node reads the same placement, so this
   is the copy the rest of the cluster would have picked too. If no copy is
   Ready the shard is reported as stranded and nothing is promoted — a shard
   with no live copy is a red cluster and the operator will not pretend
   otherwise.
4. **Promotes** with `POST /v1/_cluster/promote` to the successor, which
   bumps the shard's leadership epoch. The old leader, when it comes back,
   finds a higher epoch and steps down.
5. **Records it** in `status.shardLeaders` and emits a Kubernetes Event.

### What it refuses to do

Any of these stops the **entire** pass, with a `Failover=False` condition
saying which:

| Reason | What happened |
|---|---|
| `FailoverBlocked` | The pods could not be listed; the declared and running placements disagree about membership; a placement names a node that is not a pod of this cluster; a declared schema does not parse; no serving replica would say where an index's shards are; a pod is un-Ready with no timestamp saying since when |
| `ShardWithoutLiveCopy` | A shard's leader is gone and no copy of it is Ready |
| `PromotionRefused` | wagond said 409 — it can still reach the leader we thought was gone |

An empty Pod list and a Pod list we could not fetch are different inputs and
are kept different all the way into the decision: an unanswered list looks
exactly like a cluster where every node has died, which is the one input that
would promote everything at once.

Note what is *not* in that table: the operator never sends `force`, never
deletes or evicts a pod, never edits `spec.indices`, and never promotes
*toward* anything. It only ever moves leadership **off** a node that is gone.

### Flapping, and the pod that comes back

When the dead pod returns, the StatefulSet gives it the same name, the same
volume, its old data and a stale epoch. The operator does **not** promote it
back. It cannot: the only action it has is "move leadership off a leader that
is gone", and a pod that is Ready is not gone. So the returning pod is just a
Ready pod that leads nothing, and the engine's epoch fences anything it tries
to push.

`status.shardLeaders` is what makes that work on the *next* pass. It is one
row per shard — a table of who leads what, not a history — and it is how a
later reconcile knows that the node named first in the placement is no longer
the one taking writes. Without it the operator would read the placement, see
the name of the pod that just came back, and promote away from it a second
time. With it, the operator also notices the case that matters later: if the
node it promoted *to* then dies, that shard moves again, possibly back.

### Choosing `gracePeriodSeconds`

The default is 120. It clears, with room to spare, every way a healthy pod
stops answering for a moment — the readiness probe's own `failureThreshold`
(6 × 5s), a container restart, a kubelet hiccup, the operator's own 15-second
lease handover — and it is short enough that a writer is not down for an
hour.

It is **not** above a cold start on a large index. Restoring a snapshot and
replaying the log can take minutes, and the pod is un-Ready for all of it
(the generated `startupProbe` allows ten). On such a cluster a rolling update
will move leadership off a restarting pod. That is safe — the epoch handles
it — but it is surprising, and the way to not be surprised is to set this
above your replay time.

### Before you turn it on

- The node ids in `shard_nodes` must be **pod names** (`demo-0`, `demo-1`).
  They already are if you do not set `--node-id`: wagond defaults it to the
  hostname, which in a StatefulSet is the pod name. A placement naming
  anything else blocks failover rather than guessing.
- Each node needs the others' addresses. The operator renders them — see
  "Peers" below — so there is nothing to do, unless you have overridden
  `config.extraEnv.WAGON_PEERS`, in which case the list is yours to keep
  correct.
- The operator needs `get/list/watch` on pods and `create/patch` on
  `events.k8s.io` events. Both are in `deploy/rbac.yaml`; an operator
  upgraded in place with an older ClusterRole will report `FailoverBlocked`
  and promote nothing.
- Failover is about shard leadership. It does **not** close the rollout write
  window described under "Rolling updates", which is about the write-log
  leader and is a different mechanism.

## Peers

An index whose `shard_nodes` names another node is refused **when the index
opens** if this node has no address for it — not later, at the first request
that needs it, which is the right call and which also means a cluster with no
peer list cannot create a placed index at all.

So the operator renders one. For a three-replica `demo` in namespace
`search`:

```
WAGON_PEERS=demo-0=http://demo-0.demo-headless.search.svc:8080,
           demo-1=http://demo-1.demo-headless.search.svc:8080,
           demo-2=http://demo-2.demo-headless.search.svc:8080
```

- **The ids are pod names**, which is what an index's `shard_nodes` names and
  what wagond's `--node-id` defaults to (the hostname). One convention; there
  is nothing to keep in step.
- **Every pod is in its own list.** A StatefulSet has one pod template, so no
  pod can be given a list with itself left out. The engine only requires that
  every *other* named node has an address, and it never looks itself up: a
  shard it holds is read locally, and a shard's own primary is skipped when
  shipping writes to the copies.
- **Not rendered at all for `replicas: 1`.** A list of one pod naming itself
  teaches the engine nothing, and leaving it out means upgrading the operator
  does not touch the pod template of an existing single-node deployment.
- **`config.extraEnv.WAGON_PEERS` replaces it**, rather than being appended
  after it. Two entries with one name in a container's `env` is something
  Kubernetes permits and nothing defines; if you wrote an override you should
  get your value and not a coin toss. Override it if your pods are reachable
  by some other address — and then the list is yours to keep correct.
- **`https` when the pods serve TLS**, i.e. when `config.extraEnv` sets
  `WAGON_TLS_CERT` or `WAGON_TLS_KEY`. The probes and the operator's own client
  are derived from the same answer — see "TLS" below.

### This changes when your pods restart

Two consequences, both deliberate:

- **Upgrading to this version rolls any cluster with `replicas` above 1**,
  once, because its pod template gains an environment variable. Single-replica
  clusters are untouched.
- **Scaling a multi-replica cluster now rolls the pods.** Adding a pod changes
  the peer list, which changes the ConfigMap hash stamped on the pod template.
  This is not incidental: an existing node with no address for the new one
  refuses to open any index that places a shard there, and skips it when
  shipping writes. The restart is what teaches them. The operator takes a
  snapshot first, as it does before any rollout, so the replay is short.

## TLS

Serving it is one job and trusting it is another. Both are `spec.tls`, and
in the usual cert-manager setup both name the same Secret:

```yaml
spec:
  tls:
    certSecret:              # the pods serve HTTPS with this
      name: wagond-tls
    caSecret:                # the operator verifies them against this
      name: wagond-tls
      key: ca.crt            # the default
```

`certSecret` mounts the Secret read-only at `/etc/wagon-tls`, mode `0400`,
and renders `WAGON_TLS_CERT` and `WAGON_TLS_KEY` pointing at it. It is the only
way to get a certificate *into* a pod through this CRD: there is no general
extra-volumes field, and `config.extraEnv` can set a path but cannot put a
file there.

Three other things follow from it, all from one function
(`resources::serves_tls`) so they cannot drift apart: the rendered peer URLs
become `https://`, the generated liveness and readiness probes get
`scheme: HTTPS`, and the operator's own client switches to TLS. Setting
`WAGON_TLS_CERT` in `config.extraEnv` has the same effect on all three, for
pods whose certificate arrives some other way.

| Field | Default | What it means |
| --- | --- | --- |
| `certSecret` | unset | Mount this Secret at `/etc/wagon-tls` and serve HTTPS from it. `certKey`/`keyKey` default to `tls.crt`/`tls.key`. |
| `caSecret` | unset | Trust the PEM bundle at `key` in this Secret, in the WagonCluster's namespace. Needs `get` on Secrets — see `deploy/rbac.yaml`. |
| `caConfigMap` | unset | The same, from a ConfigMap. A CA certificate is public, so this is the lighter grant. Setting both is rejected. |
| `serverName` | unset | Verify every pod's certificate against this name instead of the pod's own DNS name. Still full verification. |
| `insecureSkipVerify` | `false` | Verify nothing at all. |

Turning TLS on rolls the pods: `certSecret` adds two variables to the
rendered ConfigMap, which changes the hash stamped on the pod template. The
operator takes its usual pre-rollout snapshot first. Rotation afterwards is
the kubelet's — it refreshes the mounted files in place — and whether wagond
picks up a new certificate without a restart is wagond's question, not the
operator's.

### What it verifies, and what to do when that fails

By default the operator requires the certificate to cover the address it
dialled — `{statefulset}-{ordinal}.{headless}.{namespace}.svc` — and to chain
to a CA you named. A cert-manager Certificate with
`dnsNames: ["*.demo-headless.search.svc"]` satisfies both and needs nothing
else.

Two failures are common, and they look different in the status:

- **`UnknownIssuer`** — the certificate is fine, you have not told the
  operator who signed it. With no `caSecret`/`caConfigMap` the operator
  trusts only its own container's CA store, which will not contain a
  cluster-private CA. Name the CA.
- **`certificate not valid for name ...`** — the chain is trusted, the name
  is not covered. Either reissue with the per-pod names, or set
  `serverName` to a name the certificate *does* carry. `serverName` keeps
  the chain check; it only changes which name is required.

`insecureSkipVerify: true` makes both go away by accepting any certificate
from anything that answers on the address. That is encryption without
authentication: on the cluster network, anything that can occupy the address
can then read the index schemas the operator applies and answer its snapshot
and promotion requests. Reach for `serverName` first; a name mismatch is the
usual reason people disable verification, and it does not require this.

### When the trust cannot be assembled

A named Secret that is not there, a key that is not in it, a bundle that is
not PEM: the operator does **not** fall back to plain HTTP and does not fall
back to trusting the certificate. It talks to no replica for that pass,
emits a `TlsClientUnavailable` Warning Event, and the reason appears in the
`IndicesReconciled` condition. The ConfigMap, Services and StatefulSet are
still applied — those are what gets a broken cluster fixed.

Clusters without `WAGON_TLS_CERT` are untouched by all of this and take
exactly the code path they did before any of it existed.

## Snapshots

`status.lastSnapshot` is populated, with a narrow meaning that is worth
reading literally: **the last snapshot the operator knows about**.

wagond takes its own periodic snapshots on `config.snapshotIntervalS` and tells
nobody — there is no endpoint that reports the newest one. The only snapshots
the operator hears about are the ones it asks for, and it asks for exactly
one: immediately before a change that will roll the pods.

That moment is the one wagond's own timer cannot know about. A restart costs a
snapshot restore plus a replay of everything written since, so taking a
snapshot first is the difference between a rollout measured in seconds and one
measured in minutes. The operator detects it by comparing the live pod
template's image and `wagon.sh/config-hash` annotation with the ones it is
about to apply; scaling and steady-state passes are not rollouts and do not
snapshot.

A failed or slow snapshot never blocks the rollout. It is logged, counted in
`wagon_operator_snapshot_failed_total`, and the apply goes ahead — otherwise a
broken snapshot path could block the upgrade that fixes the snapshot path.

The consequence: a cluster snapshotting perfectly well every five minutes can
show a `lastSnapshot` from whenever it was last upgraded. **Do not alert on
its age.** Making it mean "the last snapshot" needs wagond to expose that,
which is on the list at the bottom of this file.

## Leader election

The operator holds a `coordination.k8s.io/v1` Lease named `wagon-operator` in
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

The operator serves on `:9090` (`--probe-addr`, `WAGON_OPERATOR_PROBE_ADDR`):

| Path | What it says |
|---|---|
| `/healthz` | 200 from the moment the listener is up. Touches nothing else — a liveness probe that depended on the Kubernetes API would turn an API outage into a cluster-wide restart loop |
| `/readyz` | 503 until the controller starts, 200 after. `{"started":true,"leader":false}` |
| `/metrics` | Prometheus text |

`/readyz` is deliberately **not** gated on holding the Lease. A standby
replica contending correctly is doing its job, and marking it NotReady for the
life of the deployment would make a healthy pair look half-broken. Which
replica is working is in the body and in `wagon_operator_leader`.

The metrics, all `wagon_operator_`-prefixed:

| Metric | |
|---|---|
| `reconcile_total`, `reconcile_errors_total` | passes, and passes that failed |
| `reconcile_duration_ms_total` | divide by `reconcile_total` for the mean. There is no histogram; see the list at the bottom |
| `index_applied_total`, `index_created_total`, `index_refused_total` | the index pass. A rising `index_refused_total` is a schema conflict nobody has resolved |
| `snapshot_triggered_total`, `snapshot_failed_total` | pre-rollout snapshots |
| `failover_promoted_total` | shards whose leadership moved to a live copy |
| `failover_refused_total` | promotions wagond refused, or that could not be attempted |
| `failover_blocked_total` | passes where failover was on and the operator deliberately did nothing. Rising means nobody is reading the `Failover` condition |
| `leader` | 1 on the replica holding the Lease |
| `up` | 1 once the controller has started |

## The CRD

Group `wagon.sh`, version `v1alpha1`, kind `WagonCluster`, namespaced,
short name `wagon`, with a `status` subresource.

```yaml
spec:
  replicas: 1                    # full copies. Not shards.
  image: ghcr.io/wagondb/wagond
  version: "1.7.0"               # image tag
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
    extraEnv: {}                 # raw env, applied last, wins.
                                 # WAGON_PEERS here replaces the generated one
  tls:                           # see "TLS" above
    certSecret:                  # mounted at /etc/wagon-tls; pods serve HTTPS
      name: wagond-tls
      certKey: tls.crt           # default
      keyKey: tls.key            # default
    caSecret:                    # or caConfigMap; name exactly one
      name: wagond-tls
      key: ca.crt                # default
    serverName: ""               # verify against this instead of the pod DNS
    insecureSkipVerify: false    # verify nothing. Not a default, ever.
  indices:                       # created on every replica, see above
    - name: products
      schema: '{"name":"products","fields":[]}'
  snapshot:
    enabled: true                # false renders snapshotIntervalS as 0
    intervalSeconds: 900         # overrides config.snapshotIntervalS
    retain: 3                    # recorded, not enforced
  failover:                      # see "Failover" above
    enabled: false               # OFF by default; opt in deliberately
    gracePeriodSeconds: 120      # un-Ready for this long before we act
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
  shardLeaders:                  # who leads what, after any promotion.
    - index: posts               # One row per shard, not a history.
      shard: 0
      from: demo-0
      to: demo-1
      at: "2026-12-11T12:00:00Z"
      epoch: 3
  conditions:                    # Available, Progressing,
                                 # ReplicationConfigured, IndicesReconciled,
                                 # Failover
    - type: Available
      status: "True"
      reason: ReplicasReady
      message: 1/1 full copies are serving
      lastTransitionTime: "2026-12-11T12:00:00Z"
```

`indices[].schema` is a JSON **string**, not an embedded object. Kubernetes
requires structural schemas; an open-ended object would need
`x-kubernetes-preserve-unknown-fields`, which turns validation off entirely. A
string round-trips exactly and is validated by wagond when the schema is
actually applied.

## What the operator generates

For a `WagonCluster` named `demo` in namespace `search`:

| Object | Name | Notes |
|---|---|---|
| ConfigMap | `demo-config` | `wagon.env` (effective config, for humans), `snapshot.retain`, `index.<name>.json` per declared index |
| ServiceAccount | `demo` | No RBAC; `automountServiceAccountToken: false`. wagond never calls the Kubernetes API |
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
export CARGO_TARGET_DIR=/tmp/wagon-target-op

cargo build
cargo test
cargo clippy --all-targets -- -D warnings
```

Regenerate the CRD after any change to `src/crd.rs` — the file in `crds/` is
generated, and CI should fail if it is stale:

```sh
cargo run -- --emit-crd > crds/wagonclusters.wagon.sh.yaml
git diff --exit-code crds/     # must be clean
```

Run it against your current kubeconfig context:

```sh
cargo run -- --namespace search --log-format text --log-level debug
```

Build the image (its own context, not the repo root):

```sh
docker build -t ghcr.io/wagondb/wagon-operator:1.7.0 operator/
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

**One TLS stack, not two.** `rustls` 0.23 with the *ring* provider,
`tokio-rustls` and `rustls-pki-types` are named in `Cargo.toml` and used by
`src/tls.rs`, but none of them is new: `kube`'s own client already pulls every
one of them in (`cargo tree -i rustls`), and adding those lines changed
`Cargo.lock` by four dependency edges and zero packages. They are declared
`default-features = false` deliberately — rustls and tokio-rustls both default
to the `aws_lc_rs` provider, and taking the default would add a second crypto
library and a C toolchain to the image build. `hyper-rustls` is skipped for a
different reason: it is built around a pooling client, and the operator makes
one connection per request on purpose.

## Before this is production-ready

- Kubernetes Events for the rest of the operator. Failover emits them;
  nothing else does, so `kubectl describe` still cannot tell you when an
  index conflict or an unreachable replica started.
- Client certificates to wagond (mTLS). `spec.tls` says what the operator
  trusts about the *server*; there is no field for presenting a certificate
  of its own, so a wagond configured to require one is not reachable.
- A validating webhook or CEL rules, so `replicas > 1` can be rejected outright
  while the shared log does not exist.
- A way to read the newest snapshot out of wagond, so `status.lastSnapshot`
  can mean "the last snapshot" rather than "the last one the operator asked
  for". See "Snapshots" above.
- Snapshot pruning, or an acknowledgement that `spec.snapshot.retain` is
  wagond's job and the field belongs in `config`.
- Promotion of the *write-log* leader during a rollout, so writes do not fail
  while replica 0 restarts. `spec.failover` is not this: it moves shard
  leadership. The fencing exists in the engine; the controller that drives
  this half does not.
- Telling a cold start apart from a wedged pod. Both are un-Ready, so both
  are judged by `gracePeriodSeconds` alone; `containerStatuses[].started`
  would separate them.
- A reconcile-duration histogram. There is a `_sum`/`_count` pair, which gives
  you the mean and nothing about the tail.
