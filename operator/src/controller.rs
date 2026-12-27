//! The reconcile loop.
//!
//! One pass does six things:
//!
//! 1. read the StatefulSet as it stands, to see whether this pass is about to
//!    roll the pods;
//! 2. if it is, ask a replica for a snapshot first, so the restarts that
//!    follow have less log to replay;
//! 3. render the desired ConfigMap, Services, ServiceAccount and StatefulSet
//!    from the spec;
//! 4. server-side apply each of them, with the `WagonCluster` as controller
//!    owner so deleting the CR garbage-collects the lot;
//! 5. make the declared `spec.indices` exist on every serving replica;
//! 6. write `status` on the `WagonCluster`.
//!
//! What it deliberately does **not** do: anything resembling data movement.
//! Scaling a Wagon cluster is `.spec.replicas` -> the StatefulSet's replica
//! count and nothing else. A new replica restores the newest snapshot and
//! replays the log from the saved offset; a removed replica is simply gone, and
//! takes no data with it that the others do not already have. There is no
//! rebalance step to implement, no primary to hand over, and no quorum to keep.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{ConfigMap, Pod, Secret, Service, ServiceAccount};
use kube::api::{ListParams, Patch, PatchParams};
use kube::runtime::controller::Action;
use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::runtime::watcher;
use kube::runtime::Controller;
use kube::{Api, Client, Resource, ResourceExt};
use tracing::{error, info, warn};

use crate::crd::{CaBundleRef, ShardLeadership, WagonCluster, WagonClusterStatus, WagonCondition};
use crate::failover;
use crate::observe::Metrics;
use crate::resources::{self, FIELD_MANAGER};
use crate::tls::{CaBundle, Tls};
use crate::wagond::{self, Node, Report};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("kubernetes api: {0}")]
    Kube(#[from] kube::Error),
    #[error("serialising status: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("{0} has no namespace, but WagonCluster is namespaced")]
    MissingNamespace(String),
}

pub struct Context {
    pub client: Client,
    pub metrics: Arc<Metrics>,
    /// Publishes Events on the `WagonCluster`. `None` only in tests, which
    /// have no API server to publish to.
    pub recorder: Option<Recorder>,
}

impl Context {
    /// Put an Event on the cluster, or say in the log why we could not.
    ///
    /// Best effort on purpose. An Event that cannot be written must not fail
    /// a reconcile — least of all the reconcile that just changed which node
    /// leads a shard, where the change is the important part and the Event
    /// is the record of it.
    async fn announce(&self, cluster: &WagonCluster, event: Event) {
        let Some(recorder) = &self.recorder else {
            return;
        };
        let reason = event.reason.clone();
        if let Err(e) = recorder.publish(&event, &cluster.object_ref(&())).await {
            warn!(
                cluster = %cluster.name_any(),
                reason = %reason,
                error = %e,
                "could not publish a Kubernetes Event; the operator's own log is the only record"
            );
        }
    }
}

/// Steady-state requeue. Watches catch real changes; this is the belt to the
/// watch's braces, and the thing that keeps `status` roughly fresh.
const REQUEUE: Duration = Duration::from_secs(300);

/// Backoff after a failed reconcile.
const ERROR_REQUEUE: Duration = Duration::from_secs(15);

/// Requeue after a pass that could not reach every replica. Shorter than the
/// steady state, because a pod mid-rollout is usually back within the minute,
/// and longer than the error backoff, because nothing is actually wrong.
const INCOMPLETE_REQUEUE: Duration = Duration::from_secs(60);

pub async fn run(
    namespace: Option<String>,
    metrics: Arc<Metrics>,
    shutdown: impl std::future::Future<Output = ()> + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let client = Client::try_default().await?;

    let clusters: Api<WagonCluster> = match &namespace {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    };

    // Fail fast and legibly if the CRD is not installed, rather than looping on
    // a 404 that reads like a permissions problem.
    if let Err(e) = clusters.list(&Default::default()).await {
        anyhow::bail!(
            "cannot list WagonClusters (is the CRD installed? \
             `kubectl apply -f operator/crds/wagonclusters.wagon.sh.yaml`): {e}"
        );
    }

    let owned_sts: Api<StatefulSet> = api_for(&client, &namespace);
    let owned_svc: Api<Service> = api_for(&client, &namespace);
    let owned_cm: Api<ConfigMap> = api_for(&client, &namespace);

    info!(
        scope = namespace.as_deref().unwrap_or("cluster-wide"),
        "wagon-operator starting"
    );
    metrics
        .started
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let context = Arc::new(Context {
        recorder: Some(Recorder::new(
            client.clone(),
            Reporter {
                controller: "wagon-operator".into(),
                // Which replica acted. Two operators never act at once —
                // the Lease sees to that — but they do take over from each
                // other, and an Event that does not say which one wrote it
                // makes a handover look like a single confused process.
                instance: std::env::var("POD_NAME").ok(),
            },
        )),
        client,
        metrics: metrics.clone(),
    });

    Controller::new(clusters, watcher::Config::default())
        .owns(owned_sts, watcher::Config::default())
        .owns(owned_svc, watcher::Config::default())
        .owns(owned_cm, watcher::Config::default())
        .graceful_shutdown_on(shutdown)
        .run(reconcile, error_policy, context)
        .for_each(|res| async move {
            match res {
                Ok((obj, _action)) => info!(cluster = %obj.name, "reconciled"),
                Err(e) => error!(error = %e, "reconcile failed"),
            }
        })
        .await;

    info!("wagon-operator stopped");
    Ok(())
}

fn api_for<K>(client: &Client, namespace: &Option<String>) -> Api<K>
where
    K: Resource<Scope = k8s_openapi::NamespaceResourceScope, DynamicType = ()>,
    K: Clone + serde::de::DeserializeOwned + std::fmt::Debug,
{
    match namespace {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    }
}

async fn reconcile(cluster: Arc<WagonCluster>, ctx: Arc<Context>) -> Result<Action, Error> {
    let started = std::time::Instant::now();
    let result = reconcile_once(cluster, ctx.clone()).await;

    Metrics::incr(&ctx.metrics.reconcile_total, 1);
    Metrics::incr(
        &ctx.metrics.reconcile_duration_ms_total,
        started.elapsed().as_millis() as u64,
    );
    if result.is_err() {
        Metrics::incr(&ctx.metrics.reconcile_errors_total, 1);
    }
    result
}

async fn reconcile_once(cluster: Arc<WagonCluster>, ctx: Arc<Context>) -> Result<Action, Error> {
    let name = cluster.name_any();
    let ns = cluster
        .namespace()
        .ok_or_else(|| Error::MissingNamespace(name.clone()))?;

    let pp = PatchParams::apply(FIELD_MANAGER).force();
    let sts_api: Api<StatefulSet> = Api::namespaced(ctx.client.clone(), &ns);

    // 0. The StatefulSet as it stands. This is read before the apply rather
    //    than after it, for two reasons: it is the only way to tell whether
    //    this pass is about to change the pod template, and it is the same
    //    status we would have read afterwards anyway — the StatefulSet
    //    controller is asynchronous and has not reacted to our apply by the
    //    time the apply returns. When it does react, the `owns` watch brings
    //    us straight back here.
    let live = sts_api.get_opt(&name).await?;

    // 0b. Refuse, before anything is written, a config that cannot work.
    //
    //     This is a harder stop than the replication check, which is reported
    //     in the status and otherwise left alone — a cluster misconfigured
    //     that way still runs, and the owner may be mid-edit. A duplicated
    //     node id is different: it is damage from the moment the second pod
    //     starts, there is no symptom but wrong answers, and the only way to
    //     prevent it is to not create the pod. So nothing is applied, the
    //     reason goes in the status where `kubectl describe` shows it, and we
    //     come straight back here on the next edit.
    if let Some(problem) = cluster.spec.config.problem(cluster.spec.replicas) {
        warn!(cluster = %name, problem = %problem, "refusing to apply");
        // The snapshot id is carried forward by hand: server-side apply owns
        // the field, so a `None` here would delete the record of the last
        // snapshot rather than leave it alone.
        let previous = cluster
            .status
            .as_ref()
            .and_then(|s| s.last_snapshot.clone());
        let status = build_status(&cluster, live.as_ref(), &Report::default(), previous, None);
        let cluster_api: Api<WagonCluster> = Api::namespaced(ctx.client.clone(), &ns);
        cluster_api
            .patch_status(
                &name,
                &pp,
                &Patch::Apply(&serde_json::json!({
                    "apiVersion": WagonCluster::api_version(&()),
                    "kind": WagonCluster::kind(&()),
                    "status": status,
                })),
            )
            .await?;
        return Ok(Action::requeue(INCOMPLETE_REQUEUE));
    }

    let cm = resources::config_map(&cluster);
    let hash = resources::config_hash(&cm);
    let desired_sts = resources::stateful_set(&cluster, &hash);

    // 0c. How we will talk to the pods this pass: plain HTTP, HTTPS with a
    //     client built from `spec.tls`, or not at all because that client
    //     could not be built. Resolved before anything that dials a pod, and
    //     never resolved per request — one `ClientConfig` for the pass.
    //
    //     A failure here does not stop the Kubernetes half below. The
    //     ConfigMap, Services and StatefulSet are what gets a broken cluster
    //     *fixed*; refusing to write them because the operator cannot reach
    //     the pods it has not created yet would be a deadlock.
    let reach = tls_for(&cluster, &ns, &ctx).await;
    if let Err(problem) = &reach {
        warn!(
            cluster = %name,
            problem = %problem,
            "the pods serve TLS but the operator cannot build a client to verify them; \
             not talking to any replica this pass"
        );
        ctx.announce(
            &cluster,
            Event {
                type_: EventType::Warning,
                reason: "TlsClientUnavailable".to_string(),
                note: Some(problem.clone()),
                action: "Connect".to_string(),
                secondary: None,
            },
        )
        .await;
    }
    let tls = reach.as_ref().ok().and_then(|t| t.as_ref());

    // 1. A snapshot, if the pods are about to restart. See `take_snapshot`.
    //    Skipped entirely when the TLS client is missing: the rollout still
    //    goes ahead, exactly as it does when the snapshot request fails.
    let last_snapshot = match &reach {
        Ok(_) => take_snapshot(&cluster, live.as_ref(), &desired_sts, tls, &ctx).await,
        Err(_) => cluster
            .status
            .as_ref()
            .and_then(|s| s.last_snapshot.clone()),
    };

    // 2. ConfigMap first: the StatefulSet's pod template carries a hash of it,
    //    so the two must be written in this order or a pod could briefly mount
    //    a ConfigMap that does not match the hash it was rolled for.
    let cm_api: Api<ConfigMap> = Api::namespaced(ctx.client.clone(), &ns);
    cm_api
        .patch(
            &resources::config_map_name(&cluster),
            &pp,
            &Patch::Apply(&cm),
        )
        .await?;

    // 3. ServiceAccount.
    let sa_api: Api<ServiceAccount> = Api::namespaced(ctx.client.clone(), &ns);
    let sa = resources::service_account(&cluster);
    sa_api.patch(&name, &pp, &Patch::Apply(&sa)).await?;

    // 4. Services: headless for per-pod DNS, ClusterIP for clients.
    let svc_api: Api<Service> = Api::namespaced(ctx.client.clone(), &ns);
    let headless = resources::headless_service(&cluster);
    svc_api
        .patch(
            &resources::headless_service_name(&cluster),
            &pp,
            &Patch::Apply(&headless),
        )
        .await?;
    let client_svc = resources::client_service(&cluster);
    svc_api
        .patch(&name, &pp, &Patch::Apply(&client_svc))
        .await?;

    // 5. StatefulSet. Changing `.spec.replicas` here is the whole of scale-out.
    sts_api
        .patch(&name, &pp, &Patch::Apply(&desired_sts))
        .await?;

    // 6. The declared indices, on every replica that is serving.
    //
    //    With no usable TLS client the replicas are unreachable in the most
    //    literal sense, so that is what the report says — which puts the
    //    reason in the `IndicesReconciled` condition next to every other
    //    reason a schema did not land, and requeues on the shorter cadence.
    let report = match &reach {
        Ok(_) => apply_indices(&cluster, live.as_ref(), tls, &ctx).await,
        Err(problem) => Report {
            unreachable: vec![problem.clone()],
            ..Report::default()
        },
    };

    // 7. Leadership, if the cluster has opted into the operator changing it.
    //    A promotion is a write to a pod, so it needs the same client.
    let failover = match &reach {
        Ok(_) => run_failover(&cluster, &ns, tls, &ctx).await,
        Err(_) => None,
    };

    // 8. Status.
    let status = build_status(
        &cluster,
        live.as_ref(),
        &report,
        last_snapshot,
        failover.as_ref(),
    );

    let cluster_api: Api<WagonCluster> = Api::namespaced(ctx.client.clone(), &ns);
    let status_patch = serde_json::json!({
        "apiVersion": WagonCluster::api_version(&()),
        "kind": WagonCluster::kind(&()),
        "status": status,
    });
    cluster_api
        .patch_status(&name, &pp, &Patch::Apply(&status_patch))
        .await?;

    // A refused index is *not* an error. It is deterministic, it is in the
    // status for a human to read, and requeueing it on the error backoff
    // would mean the same four log lines a minute until someone edits the
    // spec. An unreachable or still-starting replica is neither an error nor
    // the steady state, so it gets its own middle cadence.
    let incomplete = !report.unreachable.is_empty()
        || report.nodes_not_ready > 0
        // A blocked or stranded failover is not an error either — it is a
        // situation a human resolves — but it is worth looking at again
        // sooner than five minutes from now.
        || failover.as_ref().is_some_and(|f| f.unhealthy());

    Ok(if incomplete {
        Action::requeue(INCOMPLETE_REQUEUE)
    } else {
        Action::requeue(REQUEUE)
    })
}

/// Move leadership off nodes that are gone, if `spec.failover.enabled`.
///
/// Returns `None` when failover is off, which is the default and which is
/// also how the status knows to say nothing about it at all.
///
/// This function is the Kubernetes half and nothing else: the flag, the pod
/// list, cluster DNS, the metrics and the Events. The decision and the
/// requests that carry it out are `failover::run`, which takes all of that as
/// arguments so it can be tested against a stub listener.
async fn run_failover(
    cluster: &WagonCluster,
    ns: &str,
    tls: Option<&Arc<Tls>>,
    ctx: &Context,
) -> Option<failover::Report> {
    if !cluster.spec.failover.enabled {
        return None;
    }

    // Who is alive. This is the reason any of this is safe to do at all: the
    // answer comes from the API server, and the operator holding the Lease is
    // the only one acting on it. Failover needs get/list/watch on pods; a 403
    // here is the operator's RBAC being older than this feature, and it has
    // to reach the decision as "I do not know" rather than as "nobody".
    let pods: Api<Pod> = Api::namespaced(ctx.client.clone(), ns);
    let selector = resources::selector_labels(cluster)
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",");
    let facts = pods
        .list(&ListParams::default().labels(&selector))
        .await
        .map(|list| list.items.iter().map(failover::facts).collect::<Vec<_>>())
        .map_err(|e| e.to_string());

    let headless = resources::headless_service_name(cluster);
    let known = cluster
        .status
        .as_ref()
        .map(|s| s.shard_leaders.clone())
        .unwrap_or_default();

    let report = failover::run(
        &cluster.spec.indices,
        facts,
        &known,
        cluster.spec.failover.grace_period(),
        k8s_openapi::jiff::Timestamp::now(),
        |node| Node::named(node, &headless, ns, resources::HTTP_PORT).with_tls(tls.cloned()),
    )
    .await;

    Some(announce_failover(cluster, report, ctx).await)
}

/// Count a finished pass, log it and emit its Events.
///
/// Split from the decision on purpose: everything here needs a `Context`, and
/// nothing here changes what the pass did. Announcing is best effort — see
/// `Context::announce` — and must never be the reason a promotion is reported
/// as having failed.
async fn announce_failover(
    cluster: &WagonCluster,
    report: failover::Report,
    ctx: &Context,
) -> failover::Report {
    Metrics::incr(
        &ctx.metrics.failover_promoted_total,
        report.promoted.len() as u64,
    );
    Metrics::incr(
        &ctx.metrics.failover_refused_total,
        (report.refused.len() + report.failed.len()) as u64,
    );
    if report.blocked.is_some() {
        Metrics::incr(&ctx.metrics.failover_blocked_total, 1);
    }

    for announcement in &report.events {
        if announcement.warning {
            warn!(cluster = %cluster.name_any(), reason = announcement.reason, note = %announcement.note, "failover");
        } else {
            info!(cluster = %cluster.name_any(), reason = announcement.reason, note = %announcement.note, "failover");
        }
        ctx.announce(
            cluster,
            Event {
                type_: if announcement.warning {
                    EventType::Warning
                } else {
                    EventType::Normal
                },
                reason: announcement.reason.to_string(),
                note: Some(announcement.note.clone()),
                action: announcement.action.to_string(),
                secondary: None,
            },
        )
        .await;
    }

    report
}

/// How this pass can reach the pods: the TLS client to use, or the reason
/// there is not one.
///
/// `Ok(None)` is the plain-HTTP cluster and is not a problem — it is the
/// default and the majority. `Err` is a TLS cluster whose trust could not be
/// assembled (a Secret that is not there, a bundle that is not PEM), and it
/// stops every request to a pod for the pass. It deliberately does **not**
/// fall back to plain HTTP or to trusting the certificate: both would turn a
/// configuration mistake into a silent downgrade.
type Reach = Result<Option<Arc<Tls>>, String>;

/// Build the pass's TLS client from `spec.tls`.
///
/// Read once per reconcile rather than cached: the CA in a Secret is a thing
/// humans rotate, the read is one GET against the watch cache, and a cached
/// trust store is a store that goes on trusting a CA somebody revoked.
async fn tls_for(cluster: &WagonCluster, ns: &str, ctx: &Context) -> Reach {
    // The pods decide whether there is TLS at all, and they decide it through
    // the same `config.extraEnv` that configures wagond. `spec.tls` only says
    // what to believe about a certificate once there is one.
    if !resources::serves_tls(cluster) {
        return Ok(None);
    }

    let spec = &cluster.spec.tls;
    if let Some(problem) = spec.problem() {
        return Err(problem);
    }

    let bundle = match (&spec.ca_secret, &spec.ca_config_map) {
        (Some(reference), _) => Some(ca_from_secret(reference, ns, ctx).await?),
        (_, Some(reference)) => Some(ca_from_config_map(reference, ns, ctx).await?),
        (None, None) => None,
    };

    let tls = Tls::new(
        bundle.as_ref().map(|(origin, pem)| CaBundle {
            origin: origin.clone(),
            pem,
        }),
        spec.insecure_skip_verify,
        spec.server_name.clone(),
    )
    .map_err(|e| e.to_string())?;

    info!(
        cluster = %cluster.name_any(),
        trust = tls.trust(),
        "the pods serve TLS; the operator's client will verify against this"
    );
    Ok(Some(Arc::new(tls)))
}

async fn ca_from_secret(
    reference: &CaBundleRef,
    ns: &str,
    ctx: &Context,
) -> Result<(String, Vec<u8>), String> {
    let origin = format!("Secret {ns}/{} key {}", reference.name, reference.key);
    let api: Api<Secret> = Api::namespaced(ctx.client.clone(), ns);
    let secret = api
        .get(&reference.name)
        .await
        .map_err(|e| format!("{origin}: {e}"))?;
    // Only `data`. `stringData` is write-only — the API server folds it into
    // `data` on admission — so reading it would be reading a field that is
    // never populated on the way out.
    secret
        .data
        .as_ref()
        .and_then(|d| d.get(&reference.key))
        .map(|b| (origin.clone(), b.0.clone()))
        .ok_or_else(|| format!("{origin}: the Secret exists but has no such key"))
}

async fn ca_from_config_map(
    reference: &CaBundleRef,
    ns: &str,
    ctx: &Context,
) -> Result<(String, Vec<u8>), String> {
    let origin = format!("ConfigMap {ns}/{} key {}", reference.name, reference.key);
    let api: Api<ConfigMap> = Api::namespaced(ctx.client.clone(), ns);
    let cm = api
        .get(&reference.name)
        .await
        .map_err(|e| format!("{origin}: {e}"))?;
    // PEM is text, so `data` is where it normally is; `binaryData` is checked
    // too because a bundle copied in with `--from-file` of a DER-ish name can
    // land there, and "the key is right there in the YAML" is a miserable
    // thing to argue with.
    let from_text = cm
        .data
        .as_ref()
        .and_then(|d| d.get(&reference.key))
        .map(|s| s.as_bytes().to_vec());
    let from_binary = cm
        .binary_data
        .as_ref()
        .and_then(|d| d.get(&reference.key))
        .map(|b| b.0.clone());
    from_text
        .or(from_binary)
        .map(|bytes| (origin.clone(), bytes))
        .ok_or_else(|| format!("{origin}: the ConfigMap exists but has no such key"))
}

/// Which pods exist right now, as addresses.
///
/// `min` of what the spec asks for and what the StatefulSet says it has: on
/// the way up, `status.replicas` lags the spec and the extra pods are not
/// there yet; on the way down, it leads and the extra pods are on their way
/// out. Either way the lower number is the set we can actually talk to.
fn nodes(cluster: &WagonCluster, live: Option<&StatefulSet>, tls: Option<&Arc<Tls>>) -> Vec<Node> {
    let existing = live
        .and_then(|s| s.status.as_ref())
        .map(|st| st.replicas)
        .unwrap_or(0);
    let count = existing.min(cluster.spec.replicas).max(0);
    (0..count)
        .map(|ordinal| {
            Node::pod(
                &resources::name(cluster),
                ordinal,
                &resources::headless_service_name(cluster),
                &cluster.namespace().unwrap_or_default(),
                resources::HTTP_PORT,
            )
            .with_tls(tls.cloned())
        })
        .collect()
}

async fn apply_indices(
    cluster: &WagonCluster,
    live: Option<&StatefulSet>,
    tls: Option<&Arc<Tls>>,
    ctx: &Context,
) -> Report {
    if cluster.spec.indices.is_empty() {
        return Report::default();
    }
    let nodes = nodes(cluster, live, tls);
    let report = wagond::reconcile_indices(&cluster.spec.indices, &nodes).await;

    Metrics::incr(&ctx.metrics.index_applied_total, report.accepted as u64);
    Metrics::incr(
        &ctx.metrics.index_created_total,
        report.created.len() as u64,
    );
    Metrics::incr(
        &ctx.metrics.index_refused_total,
        report.refused.len() as u64,
    );

    for refusal in &report.refused {
        // Logged as well as conditioned: the condition says what is wrong
        // now, the log says when it started.
        warn!(cluster = %cluster.name_any(), refusal, "wagond refused a declared index schema");
    }
    report
}

/// Ask replica 0 for a snapshot, if this pass is about to restart the pods.
///
/// # Why here and not on a timer
///
/// wagond takes its own periodic snapshots on `snapshotIntervalS`, and the
/// operator has no business running a second timer against the same
/// mechanism. But there is one moment wagond's timer cannot know about and the
/// operator can: the instant before the operator changes the pod template and
/// every replica restarts. A restart costs a snapshot restore plus a replay
/// of everything written since that snapshot, so taking one first is the
/// difference between a rollout that costs seconds and one that costs
/// minutes.
///
/// # It never blocks the rollout
///
/// A failed or slow snapshot is logged, counted and otherwise ignored, and
/// the apply goes ahead. The alternative — refusing to roll out because a
/// snapshot did not work — would mean a broken snapshot path could block an
/// upgrade, including the upgrade that fixes the snapshot path.
///
/// # What `status.lastSnapshot` therefore means
///
/// "The last snapshot the operator knows about", and no more than that. It is
/// not the last snapshot taken: wagond's own periodic ones happen without the
/// operator hearing about it, and there is no endpoint that reports the
/// newest one. So a cluster that is snapshotting perfectly well every five
/// minutes may show a `lastSnapshot` from last Tuesday, which was the last
/// time it was upgraded. Reading this field as a snapshot freshness alarm
/// would be wrong. It is populated because an empty field that is documented
/// as never populated is worse than a field with a narrow, stated meaning.
async fn take_snapshot(
    cluster: &WagonCluster,
    live: Option<&StatefulSet>,
    desired: &StatefulSet,
    tls: Option<&Arc<Tls>>,
    ctx: &Context,
) -> Option<String> {
    let previous = cluster
        .status
        .as_ref()
        .and_then(|s| s.last_snapshot.clone());

    if !cluster.spec.snapshot.enabled || !rollout_pending(live, desired) {
        return previous;
    }
    // Nothing is serving, so there is nothing to snapshot and the restart we
    // are about to cause costs nothing either.
    let ready = live
        .and_then(|s| s.status.as_ref())
        .and_then(|st| st.ready_replicas)
        .unwrap_or(0);
    if ready < 1 {
        return previous;
    }

    let Some(node) = nodes(cluster, live, tls).into_iter().next() else {
        return previous;
    };

    info!(cluster = %cluster.name_any(), node = %node.host, "taking a snapshot before the rollout");
    match node.snapshot().await {
        Ok(id) => {
            Metrics::incr(&ctx.metrics.snapshot_triggered_total, 1);
            let taken = snapshot_time(&id).unwrap_or_else(now);
            info!(cluster = %cluster.name_any(), snapshot = %id, "snapshot taken");
            Some(taken)
        }
        Err(e) => {
            Metrics::incr(&ctx.metrics.snapshot_failed_total, 1);
            warn!(
                cluster = %cluster.name_any(),
                error = %e,
                "could not snapshot before the rollout; rolling out anyway"
            );
            previous
        }
    }
}

/// Will applying `desired` restart the pods?
///
/// Only two things in the rendered pod template ever change: the image and
/// the ConfigMap hash, which is stamped on as an annotation precisely so that
/// a config edit rolls the pods. Comparing those two is the whole question,
/// and comparing them is much safer than diffing the templates — a
/// server-side default the API server filled in would make every pass look
/// like a change, and the operator would snapshot on a five-minute timer
/// without anyone intending it.
fn rollout_pending(live: Option<&StatefulSet>, desired: &StatefulSet) -> bool {
    let Some(live) = live else {
        // No StatefulSet yet: the pods are not restarting, they are starting.
        return false;
    };
    config_hash_of(live) != config_hash_of(desired) || image_of(live) != image_of(desired)
}

fn config_hash_of(sts: &StatefulSet) -> Option<&String> {
    sts.spec
        .as_ref()?
        .template
        .metadata
        .as_ref()?
        .annotations
        .as_ref()?
        .get("wagon.sh/config-hash")
}

fn image_of(sts: &StatefulSet) -> Option<&String> {
    sts.spec
        .as_ref()?
        .template
        .spec
        .as_ref()?
        .containers
        .first()?
        .image
        .as_ref()
}

/// wagond names a snapshot `snap-{seq:020}-{epoch_millis:013}`, so the id
/// carries the time the engine took it. Using that rather than our own clock
/// means the recorded time is the snapshot's, not the time our response
/// happened to arrive.
fn snapshot_time(id: &str) -> Option<String> {
    let millis: i64 = id.rsplit('-').next()?.parse().ok()?;
    Some(
        k8s_openapi::jiff::Timestamp::from_millisecond(millis)
            .ok()?
            .to_string(),
    )
}

fn now() -> String {
    k8s_openapi::jiff::Timestamp::now().to_string()
}

fn build_status(
    cluster: &WagonCluster,
    sts: Option<&StatefulSet>,
    report: &Report,
    last_snapshot: Option<String>,
    failover: Option<&failover::Report>,
) -> WagonClusterStatus {
    let now = k8s_openapi::jiff::Timestamp::now().to_string();
    let desired = cluster.spec.replicas;

    let (replicas, ready) = match sts.and_then(|s| s.status.as_ref()) {
        Some(st) => (Some(st.replicas), Some(st.ready_replicas.unwrap_or(0))),
        None => (None, None),
    };

    let ready_count = ready.unwrap_or(0);
    let phase = if sts.is_none() {
        "Pending"
    } else if ready_count == 0 {
        // Every replica is still restoring its snapshot and replaying the log,
        // or something is wrong. /readyz is false during replay by design.
        "Progressing"
    } else if ready_count < desired {
        "Degraded"
    } else {
        "Ready"
    };

    let mut conditions = vec![
        condition(
            "Available",
            if ready_count > 0 { "True" } else { "False" },
            if ready_count > 0 {
                "ReplicasReady"
            } else {
                "NoReadyReplicas"
            },
            &format!("{ready_count}/{desired} full copies are serving"),
            &now,
            cluster.metadata.generation,
        ),
        condition(
            "Progressing",
            if ready_count < desired {
                "True"
            } else {
                "False"
            },
            if ready_count < desired {
                "ReplicasStarting"
            } else {
                "AtDesiredScale"
            },
            if ready_count < desired {
                "replicas are restoring a snapshot and replaying the write log"
            } else {
                "all requested copies are ready"
            },
            &now,
            cluster.metadata.generation,
        ),
    ];

    // Nothing was applied if this is set; see `reconcile_once`. The condition
    // is the only place the reason appears, so it says the whole of it.
    if let Some(problem) = cluster.spec.config.problem(desired) {
        conditions.push(condition(
            "ConfigValid",
            "False",
            "InvalidConfigSpec",
            &problem,
            &now,
            cluster.metadata.generation,
        ));
    }

    // Be blunt rather than letting someone discover it from diverging search
    // results, which is a thing you find out about weeks later from a user
    // reporting that search "sometimes" misses a document.
    if let Some(problem) = cluster.spec.replication.problem(desired) {
        conditions.push(condition(
            "ReplicationConfigured",
            "False",
            "InvalidReplicationSpec",
            &problem,
            &now,
            cluster.metadata.generation,
        ));
    } else if cluster.spec.replication.enabled {
        conditions.push(condition(
            "ReplicationConfigured",
            "True",
            "SharedLog",
            "Replicas share one Kafka partition per index. Replica 0 leads and \
             accepts writes; the rest follow it and refuse them. A rolling \
             update replaces replica 0 last, and writes fail for the length of \
             that one restart: nothing promotes a follower in the meantime.",
            &now,
            cluster.metadata.generation,
        ));
    }

    if let Some(c) = indices_condition(
        cluster.spec.indices.len(),
        report,
        &now,
        cluster.metadata.generation,
    ) {
        conditions.push(c);
    }

    if let Some(f) = failover {
        conditions.push(failover_condition(f, &now, cluster.metadata.generation));
    }

    // Carried forward whether or not this pass changed anything, and whether
    // or not failover is still enabled. Server-side apply owns the field, so
    // sending an empty list would delete the record of who leads what — and
    // that record is the only thing that tells a later pass the placement's
    // first entry is not the leader any more.
    let existing: Vec<ShardLeadership> = cluster
        .status
        .as_ref()
        .map(|s| s.shard_leaders.clone())
        .unwrap_or_default();
    let shard_leaders = match failover {
        Some(f) => failover::merge_leaders(&existing, f.promoted.clone()),
        None => existing,
    };

    WagonClusterStatus {
        replicas,
        ready_replicas: ready,
        phase: Some(phase.to_string()),
        conditions,
        observed_generation: cluster.metadata.generation,
        // Carried forward by the caller when this pass took no snapshot. The
        // status is written with server-side apply and this operator owns the
        // field, so sending `None` would not leave the old value alone — it
        // would delete it.
        last_snapshot,
        shard_leaders,
    }
}

/// What the failover pass found, as a condition.
///
/// The order of these is the order in which they want a human's attention.
/// A shard with no live copy outranks everything: it is serving neither
/// reads nor writes, and no promotion fixes it. Being blocked comes next,
/// because it means the operator has stopped deciding and said why. A
/// refusal is third: wagond declined, which usually means the leader is not
/// as gone as the operator thought.
fn failover_condition(
    report: &failover::Report,
    now: &str,
    generation: Option<i64>,
) -> WagonCondition {
    let (status, reason, message) = if !report.stranded.is_empty() {
        (
            "False",
            "ShardWithoutLiveCopy",
            format!(
                "{} shard(s) have no copy that is Ready: {}. Reads and writes to them both \
                 fail, and promotion cannot help — one of those pods has to come back.",
                report.stranded.len(),
                report.stranded.join("; ")
            ),
        )
    } else if let Some(why) = &report.blocked {
        (
            "False",
            "FailoverBlocked",
            format!("No leadership was changed, deliberately: {why}"),
        )
    } else if !report.refused.is_empty() {
        (
            "False",
            "PromotionRefused",
            format!(
                "wagond refused {} promotion(s): {}. A 409 means it can still reach the \
                 leader the operator believed was gone; the operator does not send force, \
                 because two nodes that both think they lead a shard is the one failure \
                 this design exists to prevent.",
                report.refused.len(),
                report.refused.join("; ")
            ),
        )
    } else if !report.failed.is_empty() {
        (
            "False",
            "PromotionFailed",
            format!(
                "{} promotion(s) could not be attempted: {}",
                report.failed.len(),
                report.failed.join("; ")
            ),
        )
    } else if !report.promoted.is_empty() {
        (
            "True",
            "LeadershipMoved",
            format!(
                "moved {} shard(s) to a live copy: {}",
                report.promoted.len(),
                report
                    .promoted
                    .iter()
                    .map(|p| format!("{} shard {} {} -> {}", p.index, p.shard, p.from, p.to))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        )
    } else {
        (
            "True",
            "AllShardsLed",
            "every placed shard has a leader that is Ready".to_string(),
        )
    };

    condition("Failover", status, reason, &message, now, generation)
}

/// What the index pass found, as a condition.
///
/// `None` when the spec declares no indices: a condition saying nothing
/// happened about something nobody asked for is noise in every
/// `kubectl describe` for the life of the cluster.
fn indices_condition(
    declared: usize,
    report: &Report,
    now: &str,
    generation: Option<i64>,
) -> Option<WagonCondition> {
    if declared == 0 {
        return None;
    }

    // Order matters. A refusal is the one that does not fix itself, so it
    // wins over an unreachable pod, which usually does.
    let (status, reason, message) = if !report.refused.is_empty() {
        (
            "False",
            "IndexSchemaConflict",
            format!(
                "wagond refused {} of {declared} declared index schemas: {}. An index's \
                 schema describes documents that are already written, so wagond will not \
                 change it in place and the operator will not delete and recreate the \
                 index to force it — that would destroy the data. Change the schema back, \
                 declare the new one under a different index name, or delete the index \
                 yourself. Nothing here will retry until one of those happens.",
                report.refused.len(),
                report.refused.join("; ")
            ),
        )
    } else if !report.unreachable.is_empty() {
        (
            "False",
            "ReplicasUnreachable",
            format!(
                "could not reach {} replica(s) to apply the declared schemas: {}",
                report.unreachable.len(),
                report.unreachable.join("; ")
            ),
        )
    } else if report.nodes_not_ready > 0 {
        (
            "False",
            "ReplicasNotReady",
            format!(
                "{} replica(s) are still restoring a snapshot and replaying the log; \
                 their schemas will be applied once they are serving",
                report.nodes_not_ready
            ),
        )
    } else if report.nodes_applied == 0 {
        // Declared indices, no pods yet. Honest about having done nothing.
        (
            "False",
            "NoReplicas",
            format!("{declared} index schema(s) declared; no replica exists yet to apply them to"),
        )
    } else {
        (
            "True",
            "IndicesApplied",
            format!(
                "{declared} declared index schema(s) exist on all {} serving replica(s)",
                report.nodes_applied
            ),
        )
    };

    Some(condition(
        "IndicesReconciled",
        status,
        reason,
        &message,
        now,
        generation,
    ))
}

fn condition(
    type_: &str,
    status: &str,
    reason: &str,
    message: &str,
    now: &str,
    generation: Option<i64>,
) -> WagonCondition {
    WagonCondition {
        type_: type_.to_string(),
        status: status.to_string(),
        reason: reason.to_string(),
        message: message.to_string(),
        last_transition_time: now.to_string(),
        observed_generation: generation,
    }
}

/// Backoff policy.
///
/// Every failure here is either a transient API error or a spec the API server
/// rejected. Neither is helped by hammering, and neither is helped by giving up
/// — so: fixed, short-ish requeue, and log loudly enough that a permanently
/// rejected spec is visible in the operator's logs.
fn error_policy(cluster: Arc<WagonCluster>, err: &Error, _ctx: Arc<Context>) -> Action {
    warn!(
        cluster = %cluster.name_any(),
        error = %err,
        "reconcile failed, requeueing"
    );
    Action::requeue(ERROR_REQUEUE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::WagonClusterSpec;
    use k8s_openapi::api::apps::v1::StatefulSetStatus;

    fn cluster(replicas: i32) -> WagonCluster {
        let mut c = WagonCluster::new(
            "demo",
            WagonClusterSpec {
                replicas,
                ..serde_json::from_value(serde_json::json!({})).unwrap()
            },
        );
        c.metadata.namespace = Some("search".into());
        c.metadata.generation = Some(7);
        c
    }

    fn sts_with(replicas: i32, ready: i32) -> StatefulSet {
        StatefulSet {
            status: Some(StatefulSetStatus {
                replicas,
                ready_replicas: Some(ready),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn pending_before_the_statefulset_exists() {
        let s = build_status(&cluster(1), None, &Report::default(), None, None);
        assert_eq!(s.phase.as_deref(), Some("Pending"));
        assert_eq!(s.observed_generation, Some(7));
    }

    #[test]
    fn progressing_while_replaying() {
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 0)),
            &Report::default(),
            None,
            None,
        );
        assert_eq!(s.phase.as_deref(), Some("Progressing"));
    }

    #[test]
    fn degraded_when_short_of_desired() {
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 2)),
            &Report::default(),
            None,
            None,
        );
        assert_eq!(s.phase.as_deref(), Some("Degraded"));
        assert_eq!(s.ready_replicas, Some(2));
    }

    #[test]
    fn ready_at_full_scale() {
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 3)),
            &Report::default(),
            None,
            None,
        );
        assert_eq!(s.phase.as_deref(), Some("Ready"));
    }

    /// Every pod with the same node id is the misconfiguration with no
    /// symptom: the cluster comes up, every pod claims every shard placed on
    /// that id, and you find out from wrong search results. The operator can
    /// prove it from the spec alone, so it does not have to guess.
    #[test]
    fn one_node_id_for_every_pod_is_refused_above_one_replica() {
        let mut c = cluster(3);
        c.spec
            .config
            .extra_env
            .insert("WAGON_NODE_ID".into(), "wagon".into());

        let problem = c
            .spec
            .config
            .problem(c.spec.replicas)
            .expect("a spec that cannot work");
        assert!(problem.contains("WAGON_NODE_ID"), "{problem}");
        assert!(problem.contains("pod name"), "{problem}");

        let s = build_status(&c, Some(&sts_with(3, 3)), &Report::default(), None, None);
        let cond = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ConfigValid")
            .expect("the reason has to reach kubectl describe");
        assert_eq!(cond.status, "False");
        assert_eq!(cond.reason, "InvalidConfigSpec");
        assert!(cond.message.contains("WAGON_NODE_ID"), "{}", cond.message);
    }

    /// One pod has nothing to duplicate. Refusing there would be the operator
    /// overruling a configuration that demonstrably works — and scaling up is
    /// its own edit, which the check above catches before the second pod is
    /// created.
    #[test]
    fn a_single_pod_may_be_given_its_own_node_id() {
        let mut c = cluster(1);
        c.spec
            .config
            .extra_env
            .insert("WAGON_NODE_ID".into(), "wagon".into());
        assert!(c.spec.config.problem(1).is_none());

        let s = build_status(&c, Some(&sts_with(1, 1)), &Report::default(), None, None);
        assert!(!s.conditions.iter().any(|c| c.type_ == "ConfigValid"));

        // And the same spec at three replicas is refused, which is what makes
        // the scale-up safe rather than merely late.
        c.spec.replicas = 3;
        assert!(c.spec.config.problem(3).is_some());
    }

    /// Only that one variable. `extraEnv` is the escape hatch for everything
    /// this CRD does not model, and an operator that refused unfamiliar names
    /// would be no escape hatch at all.
    #[test]
    fn other_extra_env_is_left_alone() {
        let mut c = cluster(3);
        c.spec
            .config
            .extra_env
            .insert("WAGON_TLS_CERT".into(), "/etc/tls/tls.crt".into());
        c.spec
            .config
            .extra_env
            .insert("RUST_BACKTRACE".into(), "1".into());
        assert!(c.spec.config.problem(3).is_none());
    }

    #[test]
    fn several_replicas_without_replication_are_refused() {
        // The misconfiguration that costs the most to discover: each replica
        // opens its own private log, they diverge on the first write, and
        // nothing in their data says so. You find out weeks later from a user
        // reporting that search "sometimes" misses a document.
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 3)),
            &Report::default(),
            None,
            None,
        );
        let c = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ReplicationConfigured")
            .expect("a condition saying why this cannot work");
        assert_eq!(c.status, "False");
        assert!(c.message.contains("diverge"), "{}", c.message);

        let single = build_status(
            &cluster(1),
            Some(&sts_with(1, 1)),
            &Report::default(),
            None,
            None,
        );
        assert!(!single
            .conditions
            .iter()
            .any(|c| c.type_ == "ReplicationConfigured"));
    }

    #[test]
    fn replication_on_reports_what_a_rollout_will_do() {
        let mut c = cluster(3);
        c.spec.replication.enabled = true;
        c.spec.replication.brokers = vec!["redpanda:9092".into()];
        c.spec.replication.topic_prefix = "wagon".into();

        let s = build_status(&c, Some(&sts_with(3, 3)), &Report::default(), None, None);
        let cond = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ReplicationConfigured")
            .expect("a condition");
        assert_eq!(cond.status, "True");
        // The window is real and nothing closes it yet. Saying so in the
        // condition beats having someone infer otherwise from the word
        // "replication" and find out during a deploy.
        assert!(cond.message.contains("writes fail"), "{}", cond.message);
    }

    #[test]
    fn replication_without_brokers_is_refused() {
        let mut c = cluster(3);
        c.spec.replication.enabled = true;
        let s = build_status(&c, Some(&sts_with(3, 3)), &Report::default(), None, None);
        let cond = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ReplicationConfigured")
            .expect("a condition");
        assert_eq!(cond.status, "False");
        assert!(cond.message.contains("brokers"), "{}", cond.message);
    }

    // ------------------------------------------------------------ indices ---

    fn with_indices(replicas: i32, names: &[&str]) -> WagonCluster {
        let mut c = cluster(replicas);
        c.spec.indices = names
            .iter()
            .map(|n| crate::crd::IndexSpec {
                name: (*n).to_string(),
                schema: r#"{"fields":[]}"#.to_string(),
            })
            .collect();
        c
    }

    fn indices_cond(s: &WagonClusterStatus) -> Option<&WagonCondition> {
        s.conditions.iter().find(|c| c.type_ == "IndicesReconciled")
    }

    #[test]
    fn a_cluster_declaring_no_indices_gets_no_index_condition() {
        let s = build_status(
            &cluster(1),
            Some(&sts_with(1, 1)),
            &Report::default(),
            None,
            None,
        );
        assert!(indices_cond(&s).is_none());
    }

    #[test]
    fn declared_indices_that_exist_everywhere_report_true() {
        let report = Report {
            nodes_applied: 3,
            ..Default::default()
        };
        let s = build_status(
            &with_indices(3, &["products", "orders"]),
            Some(&sts_with(3, 3)),
            &report,
            None,
            None,
        );
        let c = indices_cond(&s).expect("a condition");
        assert_eq!(c.status, "True");
        assert_eq!(c.reason, "IndicesApplied");
        assert!(c.message.contains("2 declared"), "{}", c.message);
    }

    /// The one that matters. A 409 has to reach `kubectl describe` with
    /// wagond's own words and with the reason the operator is not going to do
    /// anything about it — otherwise the only record is a log line in a pod
    /// nobody is tailing.
    #[test]
    fn a_schema_conflict_says_what_is_wrong_and_that_nothing_will_retry() {
        let report = Report {
            nodes_applied: 1,
            refused: vec!["products (409): index products exists with a different schema".into()],
            ..Default::default()
        };
        let s = build_status(
            &with_indices(1, &["products"]),
            Some(&sts_with(1, 1)),
            &report,
            None,
            None,
        );
        let c = indices_cond(&s).expect("a condition");
        assert_eq!(c.status, "False");
        assert_eq!(c.reason, "IndexSchemaConflict");
        assert!(c.message.contains("different schema"), "{}", c.message);
        assert!(
            c.message.contains("will not delete and recreate"),
            "it must be explicit about the thing it is refusing to do: {}",
            c.message
        );
        assert!(c.message.contains("retry"), "{}", c.message);
    }

    /// A conflict outranks an unreachable pod: one of them resolves itself
    /// and one of them does not, and the condition has room for one reason.
    #[test]
    fn a_conflict_outranks_an_unreachable_replica() {
        let report = Report {
            nodes_applied: 1,
            refused: vec!["products (409): boom".into()],
            unreachable: vec!["demo-1...: connection refused".into()],
            ..Default::default()
        };
        let s = build_status(
            &with_indices(2, &["products"]),
            Some(&sts_with(2, 1)),
            &report,
            None,
            None,
        );
        assert_eq!(indices_cond(&s).unwrap().reason, "IndexSchemaConflict");
    }

    #[test]
    fn a_replaying_replica_is_reported_as_such_not_as_a_failure() {
        let report = Report {
            nodes_applied: 1,
            nodes_not_ready: 2,
            ..Default::default()
        };
        let s = build_status(
            &with_indices(3, &["products"]),
            Some(&sts_with(3, 1)),
            &report,
            None,
            None,
        );
        let c = indices_cond(&s).unwrap();
        assert_eq!(c.reason, "ReplicasNotReady");
        assert!(c.message.contains("replaying"), "{}", c.message);
    }

    #[test]
    fn indices_declared_before_any_pod_exists_are_not_claimed_as_applied() {
        let s = build_status(
            &with_indices(1, &["products"]),
            None,
            &Report::default(),
            None,
            None,
        );
        assert_eq!(indices_cond(&s).unwrap().reason, "NoReplicas");
    }

    #[test]
    fn pod_addresses_follow_the_statefulset_and_never_exceed_what_exists() {
        let c = with_indices(3, &["products"]);
        // Scaling up: only the pod that exists is addressable.
        let hosts: Vec<_> = nodes(&c, Some(&sts_with(1, 1)), None)
            .into_iter()
            .map(|n| n.host)
            .collect();
        assert_eq!(hosts, vec!["demo-0.demo-headless.search.svc".to_string()]);

        // Scaling down: the spec is the ceiling, not the live count.
        assert_eq!(nodes(&c, Some(&sts_with(9, 9)), None).len(), 3);
        assert!(nodes(&c, None, None).is_empty());
    }

    // ----------------------------------------------------------- failover ---

    fn leadership(shard: u32, from: &str, to: &str) -> ShardLeadership {
        ShardLeadership {
            index: "posts".into(),
            shard,
            from: from.into(),
            to: to.into(),
            at: "2026-12-14T09:00:00Z".into(),
            epoch: Some(3),
        }
    }

    fn failover_cond(s: &WagonClusterStatus) -> Option<&WagonCondition> {
        s.conditions.iter().find(|c| c.type_ == "Failover")
    }

    /// Disabled is the default, and a cluster that never asked for failover
    /// must not even be told about it: a condition that says "off" on every
    /// `kubectl describe` forever is noise, and noise is what stops people
    /// reading conditions.
    #[test]
    fn a_cluster_that_did_not_ask_for_failover_hears_nothing_about_it() {
        let c = cluster(3);
        assert!(!c.spec.failover.enabled, "the default must be off");
        let s = build_status(&c, Some(&sts_with(3, 3)), &Report::default(), None, None);
        assert!(failover_cond(&s).is_none());
        assert!(s.shard_leaders.is_empty());
    }

    #[test]
    fn a_pass_that_promoted_nothing_says_so_plainly() {
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 3)),
            &Report::default(),
            None,
            Some(&failover::Report::default()),
        );
        let c = failover_cond(&s).expect("a condition");
        assert_eq!(c.status, "True");
        assert_eq!(c.reason, "AllShardsLed");
    }

    #[test]
    fn a_promotion_reaches_the_status_as_a_condition_and_a_row() {
        let report = failover::Report {
            promoted: vec![leadership(0, "demo-0", "demo-1")],
            ..Default::default()
        };
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 2)),
            &Report::default(),
            None,
            Some(&report),
        );
        let c = failover_cond(&s).expect("a condition");
        assert_eq!(c.status, "True");
        assert_eq!(c.reason, "LeadershipMoved");
        assert!(c.message.contains("demo-0 -> demo-1"), "{}", c.message);
        assert_eq!(s.shard_leaders, vec![leadership(0, "demo-0", "demo-1")]);
    }

    /// Server-side apply owns `shardLeaders`, so a pass that promotes
    /// nothing has to resend the table or the API server deletes it — and
    /// deleting it would make the next pass think the placement's first
    /// entry still leads, and promote away from a node that is already
    /// nobody's leader.
    #[test]
    fn the_leadership_table_survives_a_pass_that_promoted_nothing() {
        let mut c = cluster(3);
        c.status = Some(WagonClusterStatus {
            shard_leaders: vec![leadership(0, "demo-0", "demo-1")],
            ..Default::default()
        });

        for failover in [None, Some(&failover::Report::default())] {
            let s = build_status(
                &c,
                Some(&sts_with(3, 3)),
                &Report::default(),
                None,
                failover,
            );
            assert_eq!(
                s.shard_leaders,
                vec![leadership(0, "demo-0", "demo-1")],
                "the record must outlive the pass that made it"
            );
        }
    }

    #[test]
    fn being_blocked_is_reported_as_a_deliberate_refusal() {
        let report = failover::Report {
            blocked: Some("the pods could not be listed".into()),
            ..Default::default()
        };
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 2)),
            &Report::default(),
            None,
            Some(&report),
        );
        let c = failover_cond(&s).expect("a condition");
        assert_eq!(c.status, "False");
        assert_eq!(c.reason, "FailoverBlocked");
        assert!(c.message.contains("deliberately"), "{}", c.message);
        assert!(c.message.contains("could not be listed"), "{}", c.message);
    }

    /// A shard with no live copy outranks everything else: it is serving
    /// neither reads nor writes, and the condition has room for one reason.
    #[test]
    fn a_shard_with_no_live_copy_outranks_the_other_reasons() {
        let report = failover::Report {
            blocked: Some("something else".into()),
            refused: vec!["a refusal".into()],
            stranded: vec!["posts shard 1 has no copy that is Ready".into()],
            ..Default::default()
        };
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 0)),
            &Report::default(),
            None,
            Some(&report),
        );
        let c = failover_cond(&s).expect("a condition");
        assert_eq!(c.reason, "ShardWithoutLiveCopy");
        assert!(c.message.contains("promotion cannot help"), "{}", c.message);
    }

    #[test]
    fn a_refusal_says_that_force_is_not_coming() {
        let report = failover::Report {
            refused: vec!["posts shard 0: demo-1 refused (409): leader is reachable".into()],
            ..Default::default()
        };
        let s = build_status(
            &cluster(3),
            Some(&sts_with(3, 3)),
            &Report::default(),
            None,
            Some(&report),
        );
        let c = failover_cond(&s).expect("a condition");
        assert_eq!(c.status, "False");
        assert_eq!(c.reason, "PromotionRefused");
        assert!(c.message.contains("does not send force"), "{}", c.message);
    }

    // ----------------------------------------------------------- snapshot ---

    fn sts_rendered(cluster: &WagonCluster, hash: &str) -> StatefulSet {
        resources::stateful_set(cluster, hash)
    }

    #[test]
    fn an_unchanged_spec_is_not_a_rollout() {
        let c = cluster(1);
        let a = sts_rendered(&c, "deadbeef");
        let b = sts_rendered(&c, "deadbeef");
        assert!(
            !rollout_pending(Some(&a), &b),
            "a steady-state pass must not snapshot every five minutes"
        );
    }

    #[test]
    fn a_config_change_or_an_image_change_is_a_rollout() {
        let c = cluster(1);
        let live = sts_rendered(&c, "deadbeef");
        assert!(rollout_pending(Some(&live), &sts_rendered(&c, "f00df00d")));

        // Derived from the version under test rather than written out, so
        // that bumping the default version does not silently turn this
        // into a comparison of something with itself -- which is what
        // happened the first time the default moved.
        let mut upgraded = cluster(1);
        assert_ne!(upgraded.spec.version, "9.9.9", "pick another test version");
        upgraded.spec.version = "9.9.9".into();
        assert!(rollout_pending(
            Some(&live),
            &sts_rendered(&upgraded, "deadbeef")
        ));
    }

    #[test]
    fn creating_a_cluster_is_not_a_rollout() {
        let c = cluster(1);
        assert!(!rollout_pending(None, &sts_rendered(&c, "deadbeef")));
    }

    /// `.spec.replicas` by itself is not what `rollout_pending` looks at: a
    /// StatefulSet adds or removes a pod without touching the ones already
    /// running.
    ///
    /// Note what this does *not* say any more. Scaling a multi-replica
    /// cluster changes `WAGON_PEERS`, which changes the ConfigMap hash, which
    /// is stamped on the pod template — so in the real loop, where the hash
    /// is computed rather than passed in, scaling 3 -> 4 *is* a rollout and
    /// does snapshot first. That is required: a node with no address for
    /// the new pod refuses to open any index placing a shard there. See
    /// `resources::tests::adding_a_pod_changes_the_peer_list_and_therefore_rolls_the_others`.
    #[test]
    fn the_replica_count_alone_is_not_a_rollout() {
        let live = sts_rendered(&cluster(1), "deadbeef");
        assert!(!rollout_pending(
            Some(&live),
            &sts_rendered(&cluster(5), "deadbeef")
        ));
    }

    #[test]
    fn the_snapshot_time_comes_from_the_id_wagond_assigned() {
        let t = snapshot_time("snap-00000000000000000003-1765000000000").unwrap();
        assert!(t.starts_with("2025-12-06T"), "{t}");
    }

    #[test]
    fn an_unparseable_snapshot_id_does_not_invent_a_time() {
        assert!(snapshot_time("snapshot").is_none());
        assert!(snapshot_time("snap-3-not-a-number").is_none());
    }

    /// Server-side apply owns this field, so a pass that takes no snapshot
    /// has to resend the old value or the API server deletes it.
    #[test]
    fn last_snapshot_survives_a_pass_that_took_none() {
        let s = build_status(
            &cluster(1),
            Some(&sts_with(1, 1)),
            &Report::default(),
            Some("2026-12-14T09:00:00Z".to_string()),
            None,
        );
        assert_eq!(s.last_snapshot.as_deref(), Some("2026-12-14T09:00:00Z"));
    }
}
