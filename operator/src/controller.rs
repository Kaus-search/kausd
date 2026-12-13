//! The reconcile loop.
//!
//! One pass does four things:
//!
//! 1. render the desired ConfigMap, Services, ServiceAccount and StatefulSet
//!    from the spec;
//! 2. server-side apply each of them, with the `KausCluster` as controller
//!    owner so deleting the CR garbage-collects the lot;
//! 3. read the StatefulSet's status back;
//! 4. write `status` on the `KausCluster`.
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
}

/// Steady-state requeue. Watches catch real changes; this is the belt to the
/// watch's braces, and the thing that keeps `status` roughly fresh.
const REQUEUE: Duration = Duration::from_secs(300);

/// Backoff after a failed reconcile.
const ERROR_REQUEUE: Duration = Duration::from_secs(15);

pub async fn run(namespace: Option<String>) -> anyhow::Result<()> {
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

    Controller::new(clusters, watcher::Config::default())
        .owns(owned_sts, watcher::Config::default())
        .owns(owned_svc, watcher::Config::default())
        .owns(owned_cm, watcher::Config::default())
        .shutdown_on_signal()
        .run(reconcile, error_policy, Arc::new(Context { client }))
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
    let name = cluster.name_any();
    let ns = cluster
        .namespace()
        .ok_or_else(|| Error::MissingNamespace(name.clone()))?;

    let pp = PatchParams::apply(FIELD_MANAGER).force();

    // 1. ConfigMap first: the StatefulSet's pod template carries a hash of it,
    //    so the two must be written in this order or a pod could briefly mount
    //    a ConfigMap that does not match the hash it was rolled for.
    let cm = resources::config_map(&cluster);
    let cm_api: Api<ConfigMap> = Api::namespaced(ctx.client.clone(), &ns);
    cm_api
        .patch(
            &resources::config_map_name(&cluster),
            &pp,
            &Patch::Apply(&cm),
        )
        .await?;
    let hash = resources::config_hash(&cm);

    // 2. ServiceAccount.
    let sa_api: Api<ServiceAccount> = Api::namespaced(ctx.client.clone(), &ns);
    let sa = resources::service_account(&cluster);
    sa_api.patch(&name, &pp, &Patch::Apply(&sa)).await?;

    // 3. Services: headless for per-pod DNS, ClusterIP for clients.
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

    // 4. StatefulSet. Changing `.spec.replicas` here is the whole of scale-out.
    let sts = resources::stateful_set(&cluster, &hash);
    let sts_api: Api<StatefulSet> = Api::namespaced(ctx.client.clone(), &ns);
    sts_api.patch(&name, &pp, &Patch::Apply(&sts)).await?;

    // 5. Status from what the StatefulSet actually reports.
    let observed = sts_api.get_opt(&name).await?;
    let status = build_status(&cluster, observed.as_ref());

    let cluster_api: Api<KausCluster> = Api::namespaced(ctx.client.clone(), &ns);
    let status_patch = serde_json::json!({
        "apiVersion": KausCluster::api_version(&()),
        "kind": KausCluster::kind(&()),
        "status": status,
    });
    cluster_api
        .patch_status(&name, &pp, &Patch::Apply(&status_patch))
        .await?;

    Ok(Action::requeue(REQUEUE))
}

fn build_status(cluster: &KausCluster, sts: Option<&StatefulSet>) -> KausClusterStatus {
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

    KausClusterStatus {
        replicas,
        ready_replicas: ready,
        phase: Some(phase.to_string()),
        conditions,
        observed_generation: cluster.metadata.generation,
        // Not populated in v0.1: kausd does not report snapshot progress in a
        // form the operator can read yet.
        last_snapshot: None,
    }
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
        let s = build_status(&cluster(1), None);
        assert_eq!(s.phase.as_deref(), Some("Pending"));
        assert_eq!(s.observed_generation, Some(7));
    }

    #[test]
    fn progressing_while_replaying() {
        let s = build_status(&cluster(3), Some(&sts_with(3, 0)));
        assert_eq!(s.phase.as_deref(), Some("Progressing"));
    }

    #[test]
    fn degraded_when_short_of_desired() {
        let s = build_status(&cluster(3), Some(&sts_with(3, 2)));
        assert_eq!(s.phase.as_deref(), Some("Degraded"));
        assert_eq!(s.ready_replicas, Some(2));
    }

    #[test]
    fn ready_at_full_scale() {
        let s = build_status(&cluster(3), Some(&sts_with(3, 3)));
        assert_eq!(s.phase.as_deref(), Some("Ready"));
    }

    #[test]
    fn several_replicas_without_replication_are_refused() {
        // The misconfiguration that costs the most to discover: each replica
        // opens its own private log, they diverge on the first write, and
        // nothing in their data says so. You find out weeks later from a user
        // reporting that search "sometimes" misses a document.
        let s = build_status(&cluster(3), Some(&sts_with(3, 3)));
        let c = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ReplicationConfigured")
            .expect("a condition saying why this cannot work");
        assert_eq!(c.status, "False");
        assert!(c.message.contains("diverge"), "{}", c.message);

        let single = build_status(&cluster(1), Some(&sts_with(1, 1)));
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

        let s = build_status(&c, Some(&sts_with(3, 3)));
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
        let s = build_status(&c, Some(&sts_with(3, 3)));
        let cond = s
            .conditions
            .iter()
            .find(|c| c.type_ == "ReplicationConfigured")
            .expect("a condition");
        assert_eq!(cond.status, "False");
        assert!(cond.message.contains("brokers"), "{}", cond.message);
    }
}
