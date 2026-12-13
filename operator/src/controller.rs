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
//! 4. server-side apply each of them, with the `KausCluster` as controller
//!    owner so deleting the CR garbage-collects the lot;
//! 5. make the declared `spec.indices` exist on every serving replica;
//! 6. write `status` on the `KausCluster`.
//!
//! What it deliberately does **not** do: anything resembling data movement.
//! Scaling a Kaus cluster is `.spec.replicas` -> the StatefulSet's replica
//! count and nothing else. A new replica restores the newest snapshot and
//! replays the log from the saved offset; a removed replica is simply gone, and
//! takes no data with it that the others do not already have. There is no
//! rebalance step to implement, no primary to hand over, and no quorum to keep.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{ConfigMap, Service, ServiceAccount};
use kube::api::{Patch, PatchParams};
use kube::runtime::controller::Action;
use kube::runtime::watcher;
use kube::runtime::Controller;
use kube::{Api, Client, Resource, ResourceExt};
use tracing::{error, info, warn};

use crate::crd::{KausCluster, KausClusterStatus, KausCondition};
use crate::kausd::{self, Node, Report};
use crate::observe::Metrics;
use crate::resources::{self, FIELD_MANAGER};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("kubernetes api: {0}")]
    Kube(#[from] kube::Error),
    #[error("serialising status: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("{0} has no namespace, but KausCluster is namespaced")]
    MissingNamespace(String),
}

pub struct Context {
    pub client: Client,
    pub metrics: Arc<Metrics>,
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

    let clusters: Api<KausCluster> = match &namespace {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    };

    // Fail fast and legibly if the CRD is not installed, rather than looping on
    // a 404 that reads like a permissions problem.
    if let Err(e) = clusters.list(&Default::default()).await {
        anyhow::bail!(
            "cannot list KausClusters (is the CRD installed? \
             `kubectl apply -f operator/crds/kausclusters.kaus.sh.yaml`): {e}"
        );
    }

    let owned_sts: Api<StatefulSet> = api_for(&client, &namespace);
    let owned_svc: Api<Service> = api_for(&client, &namespace);
    let owned_cm: Api<ConfigMap> = api_for(&client, &namespace);

    info!(
        scope = namespace.as_deref().unwrap_or("cluster-wide"),
        "kaus-operator starting"
    );
    metrics
        .started
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let context = Arc::new(Context {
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

    info!("kaus-operator stopped");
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

async fn reconcile(cluster: Arc<KausCluster>, ctx: Arc<Context>) -> Result<Action, Error> {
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

async fn reconcile_once(cluster: Arc<KausCluster>, ctx: Arc<Context>) -> Result<Action, Error> {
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

    let cm = resources::config_map(&cluster);
    let hash = resources::config_hash(&cm);
    let desired_sts = resources::stateful_set(&cluster, &hash);

    // 1. A snapshot, if the pods are about to restart. See `take_snapshot`.
    let last_snapshot = take_snapshot(&cluster, live.as_ref(), &desired_sts, &ctx).await;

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
    let report = apply_indices(&cluster, live.as_ref(), &ctx).await;

    // 7. Status.
    let status = build_status(&cluster, live.as_ref(), &report, last_snapshot);

    let cluster_api: Api<KausCluster> = Api::namespaced(ctx.client.clone(), &ns);
    let status_patch = serde_json::json!({
        "apiVersion": KausCluster::api_version(&()),
        "kind": KausCluster::kind(&()),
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
    Ok(
        if !report.unreachable.is_empty() || report.nodes_not_ready > 0 {
            Action::requeue(INCOMPLETE_REQUEUE)
        } else {
            Action::requeue(REQUEUE)
        },
    )
}

/// Which pods exist right now, as addresses.
///
/// `min` of what the spec asks for and what the StatefulSet says it has: on
/// the way up, `status.replicas` lags the spec and the extra pods are not
/// there yet; on the way down, it leads and the extra pods are on their way
/// out. Either way the lower number is the set we can actually talk to.
fn nodes(cluster: &KausCluster, live: Option<&StatefulSet>) -> Vec<Node> {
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
        })
        .collect()
}

async fn apply_indices(cluster: &KausCluster, live: Option<&StatefulSet>, ctx: &Context) -> Report {
    if cluster.spec.indices.is_empty() {
        return Report::default();
    }
    let nodes = nodes(cluster, live);
    let report = kausd::reconcile_indices(&cluster.spec.indices, &nodes).await;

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
        warn!(cluster = %cluster.name_any(), refusal, "kausd refused a declared index schema");
    }
    report
}

/// Ask replica 0 for a snapshot, if this pass is about to restart the pods.
///
/// # Why here and not on a timer
///
/// kausd takes its own periodic snapshots on `snapshotIntervalS`, and the
/// operator has no business running a second timer against the same
/// mechanism. But there is one moment kausd's timer cannot know about and the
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
/// not the last snapshot taken: kausd's own periodic ones happen without the
/// operator hearing about it, and there is no endpoint that reports the
/// newest one. So a cluster that is snapshotting perfectly well every five
/// minutes may show a `lastSnapshot` from last Tuesday, which was the last
/// time it was upgraded. Reading this field as a snapshot freshness alarm
/// would be wrong. It is populated because an empty field that is documented
/// as never populated is worse than a field with a narrow, stated meaning.
async fn take_snapshot(
    cluster: &KausCluster,
    live: Option<&StatefulSet>,
    desired: &StatefulSet,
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

    let Some(node) = nodes(cluster, live).into_iter().next() else {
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
        .get("kaus.sh/config-hash")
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

/// kausd names a snapshot `snap-{seq:020}-{epoch_millis:013}`, so the id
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
    cluster: &KausCluster,
    sts: Option<&StatefulSet>,
    report: &Report,
    last_snapshot: Option<String>,
) -> KausClusterStatus {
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

    KausClusterStatus {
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
    }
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
) -> Option<KausCondition> {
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
                "kausd refused {} of {declared} declared index schemas: {}. An index's \
                 schema describes documents that are already written, so kausd will not \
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
) -> KausCondition {
    KausCondition {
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
fn error_policy(cluster: Arc<KausCluster>, err: &Error, _ctx: Arc<Context>) -> Action {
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
    use crate::crd::KausClusterSpec;
    use k8s_openapi::api::apps::v1::StatefulSetStatus;

    fn cluster(replicas: i32) -> KausCluster {
        let mut c = KausCluster::new(
            "demo",
            KausClusterSpec {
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
        let s = build_status(&cluster(1), None, &Report::default(), None);
        assert_eq!(s.phase.as_deref(), Some("Pending"));
        assert_eq!(s.observed_generation, Some(7));
    }

    #[test]
    fn progressing_while_replaying() {
        let s = build_status(&cluster(3), Some(&sts_with(3, 0)), &Report::default(), None);
        assert_eq!(s.phase.as_deref(), Some("Progressing"));
    }

    #[test]
    fn degraded_when_short_of_desired() {
        let s = build_status(&cluster(3), Some(&sts_with(3, 2)), &Report::default(), None);
        assert_eq!(s.phase.as_deref(), Some("Degraded"));
        assert_eq!(s.ready_replicas, Some(2));
    }

    #[test]
    fn ready_at_full_scale() {
        let s = build_status(&cluster(3), Some(&sts_with(3, 3)), &Report::default(), None);
        assert_eq!(s.phase.as_deref(), Some("Ready"));
    }

    #[test]
    fn several_replicas_without_replication_are_refused() {
        // The misconfiguration that costs the most to discover: each replica
        // opens its own private log, they diverge on the first write, and
        // nothing in their data says so. You find out weeks later from a user
        // reporting that search "sometimes" misses a document.
        let s = build_status(&cluster(3), Some(&sts_with(3, 3)), &Report::default(), None);
        let c = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ReplicationConfigured")
            .expect("a condition saying why this cannot work");
        assert_eq!(c.status, "False");
        assert!(c.message.contains("diverge"), "{}", c.message);

        let single = build_status(&cluster(1), Some(&sts_with(1, 1)), &Report::default(), None);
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
        c.spec.replication.topic_prefix = "kaus".into();

        let s = build_status(&c, Some(&sts_with(3, 3)), &Report::default(), None);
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
        let s = build_status(&c, Some(&sts_with(3, 3)), &Report::default(), None);
        let cond = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ReplicationConfigured")
            .expect("a condition");
        assert_eq!(cond.status, "False");
        assert!(cond.message.contains("brokers"), "{}", cond.message);
    }

    // ------------------------------------------------------------ indices ---

    fn with_indices(replicas: i32, names: &[&str]) -> KausCluster {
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

    fn indices_cond(s: &KausClusterStatus) -> Option<&KausCondition> {
        s.conditions.iter().find(|c| c.type_ == "IndicesReconciled")
    }

    #[test]
    fn a_cluster_declaring_no_indices_gets_no_index_condition() {
        let s = build_status(&cluster(1), Some(&sts_with(1, 1)), &Report::default(), None);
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
        );
        let c = indices_cond(&s).expect("a condition");
        assert_eq!(c.status, "True");
        assert_eq!(c.reason, "IndicesApplied");
        assert!(c.message.contains("2 declared"), "{}", c.message);
    }

    /// The one that matters. A 409 has to reach `kubectl describe` with
    /// kausd's own words and with the reason the operator is not going to do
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
        );
        assert_eq!(indices_cond(&s).unwrap().reason, "NoReplicas");
    }

    #[test]
    fn pod_addresses_follow_the_statefulset_and_never_exceed_what_exists() {
        let c = with_indices(3, &["products"]);
        // Scaling up: only the pod that exists is addressable.
        let hosts: Vec<_> = nodes(&c, Some(&sts_with(1, 1)))
            .into_iter()
            .map(|n| n.host)
            .collect();
        assert_eq!(hosts, vec!["demo-0.demo-headless.search.svc".to_string()]);

        // Scaling down: the spec is the ceiling, not the live count.
        assert_eq!(nodes(&c, Some(&sts_with(9, 9))).len(), 3);
        assert!(nodes(&c, None).is_empty());
    }

    // ----------------------------------------------------------- snapshot ---

    fn sts_rendered(cluster: &KausCluster, hash: &str) -> StatefulSet {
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

        let mut upgraded = cluster(1);
        upgraded.spec.version = "0.2.0".into();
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

    /// Scaling is not a rollout either: a StatefulSet adds or removes a pod
    /// without touching the ones already running, so there is nothing to
    /// snapshot ahead of.
    #[test]
    fn scaling_is_not_a_rollout() {
        let live = sts_rendered(&cluster(1), "deadbeef");
        assert!(!rollout_pending(
            Some(&live),
            &sts_rendered(&cluster(5), "deadbeef")
        ));
    }

    #[test]
    fn the_snapshot_time_comes_from_the_id_kausd_assigned() {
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
        );
        assert_eq!(s.last_snapshot.as_deref(), Some("2026-12-14T09:00:00Z"));
    }
}
