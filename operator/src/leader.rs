//! Leader election over a `coordination.k8s.io/v1` Lease.
//!
//! # Why a Lease and not a refusal
//!
//! The alternative considered was the blunt one: have the operator read its
//! own Deployment on startup and refuse to run if `spec.replicas` is more
//! than one. It was rejected, and it is worth writing down why, because it is
//! the cheaper change and on the face of it the safer one.
//!
//! It does not actually detect the thing it claims to. Two operators fighting
//! does not require a Deployment scaled to two: it happens when somebody
//! applies the manifests twice under different names, when a rollout overlaps
//! because the strategy is `RollingUpdate`, and when a half-partitioned node
//! keeps running a pod the control plane has written off. A replica count
//! read at startup sees none of those. So the refusal would buy a comforting
//! error message for the one case people already get right, and nothing at
//! all for the three they do not — while costing a new RBAC rule on
//! Deployments and a hard dependency on the operator knowing its own
//! Deployment's name.
//!
//! A Lease asks the right question — "is anyone else doing this right now?" —
//! and answers it continuously rather than once. It also makes two replicas
//! *useful* instead of merely tolerable: the standby takes over in one lease
//! duration instead of waiting for a node to be declared dead.
//!
//! # What this is not
//!
//! This is not fencing. Nothing here stops a paused-then-resumed process from
//! issuing one more write after its lease expired. For this operator that is
//! acceptable and it is worth being precise about why: every write it makes
//! is a server-side apply of an object rendered deterministically from the
//! spec, plus a status patch. A straggler's apply writes the same bytes the
//! new leader is writing. The failure mode is a redundant write, not a
//! divergent one.
//!
//! That argument holds only as long as the operator's writes stay
//! deterministic functions of the spec. The moment one of them is not — a
//! generated name, a delete, anything that reads state and then acts on it —
//! this comment stops being true and the operator needs real fencing.
//!
//! # Losing the lease
//!
//! The process exits. It does not try to carry on as a standby, because the
//! interesting reason to lose a lease is that the API server stopped
//! answering us, and a process that has lost touch with the API server has
//! nothing useful left to do. Exiting is also the only way to be sure no
//! half-finished reconcile is still in flight somewhere in the task tree.
//! Kubernetes restarts the container and it contends again from a clean
//! state.

use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, ObjectMeta};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Patch, PatchParams, PostParams};
use kube::{Api, Client};
use tracing::{info, warn};

use crate::observe::Metrics;

/// How long a lease is good for after its last renewal. Fifteen seconds is
/// the figure every other controller in a Kubernetes cluster uses, and
/// matching it means failover takes about as long as people already expect.
pub const LEASE_DURATION: Duration = Duration::from_secs(15);

/// Renew at a third of the duration, so two renewals can fail before the
/// lease is at risk.
pub const RENEW_EVERY: Duration = Duration::from_secs(5);

/// How long to wait between attempts while another replica holds the lease.
pub const RETRY_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct Election {
    api: Api<Lease>,
    name: String,
    identity: String,
}

impl Election {
    pub fn new(client: Client, namespace: &str, name: &str, identity: String) -> Election {
        Election {
            api: Api::namespaced(client, namespace),
            name: name.to_string(),
            identity,
        }
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Who this process calls itself in the Lease.
    ///
    /// The pod name alone is not enough. A pod that is restarted keeps its
    /// name, so a crashed-and-restarted operator would look to itself like
    /// the existing holder and renew a lease it never acquired — skipping
    /// the wait that exists precisely so an orphaned holder's work has
    /// drained. The start time makes each run of the process distinct.
    pub fn identity_for(pod_name: &str, started: Timestamp) -> String {
        format!("{pod_name}_{}", started.as_millisecond())
    }

    /// Block until this process holds the lease.
    ///
    /// Takes the metrics so it can mark the process ready as soon as it has
    /// had one answer from the API server, won or lost. A standby waiting
    /// here is working correctly and must report itself ready; a replica that
    /// reported NotReady for every second it spent standing by would make a
    /// healthy pair look half-broken forever.
    pub async fn acquire(&self, metrics: &Metrics) -> Result<(), kube::Error> {
        let mut announced = None;
        loop {
            let held = self.try_acquire_or_renew().await?;
            metrics
                .started
                .store(true, std::sync::atomic::Ordering::Relaxed);
            match held {
                Held::Yes { transitioned } => {
                    if transitioned {
                        info!(identity = %self.identity, lease = %self.name, "acquired the lease");
                    }
                    return Ok(());
                }
                Held::By(other) => {
                    // Log the first time and on every change of holder, not
                    // once every two seconds for the life of the standby.
                    if announced.as_deref() != Some(other.as_str()) {
                        info!(holder = %other, lease = %self.name, "another operator holds the lease; standing by");
                        announced = Some(other);
                    }
                    tokio::time::sleep(RETRY_EVERY).await;
                }
            }
        }
    }

    /// Renew forever. Returns when the lease is lost or cannot be renewed,
    /// with the reason, which the caller turns into a shutdown.
    pub async fn keep(&self, metrics: Arc<Metrics>) -> String {
        loop {
            tokio::time::sleep(RENEW_EVERY).await;
            match self.try_acquire_or_renew().await {
                Ok(Held::Yes { .. }) => {}
                Ok(Held::By(other)) => {
                    metrics
                        .leader
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    return format!("the lease was taken by {other}");
                }
                Err(e) => {
                    metrics
                        .leader
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    return format!("renewing the lease failed: {e}");
                }
            }
        }
    }

    async fn try_acquire_or_renew(&self) -> Result<Held, kube::Error> {
        let now = Timestamp::now();

        let existing = match self.api.get_opt(&self.name).await? {
            Some(lease) => lease,
            None => return self.create(now).await,
        };

        let spec = existing.spec.clone().unwrap_or_default();
        let holder = spec.holder_identity.clone().unwrap_or_default();

        if holder == self.identity {
            return self.write(existing, now, false).await;
        }
        if !expired(&spec, now) {
            return Ok(Held::By(holder));
        }

        warn!(
            previous = %holder,
            lease = %self.name,
            "the lease has expired; taking it over"
        );
        self.write(existing, now, true).await
    }

    async fn create(&self, now: Timestamp) -> Result<Held, kube::Error> {
        let lease = Lease {
            metadata: ObjectMeta {
                name: Some(self.name.clone()),
                ..Default::default()
            },
            spec: Some(LeaseSpec {
                holder_identity: Some(self.identity.clone()),
                lease_duration_seconds: Some(LEASE_DURATION.as_secs() as i32),
                acquire_time: Some(MicroTime(now)),
                renew_time: Some(MicroTime(now)),
                lease_transitions: Some(0),
                ..Default::default()
            }),
        };
        match self.api.create(&PostParams::default(), &lease).await {
            Ok(_) => Ok(Held::Yes { transitioned: true }),
            // Someone created it between our get and our create. That is the
            // race this whole mechanism exists to resolve, and losing it is a
            // perfectly ordinary outcome.
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(Held::By("another replica".into())),
            Err(e) => Err(e),
        }
    }

    /// Write our claim, using the object's `resourceVersion` as the guard.
    ///
    /// `replace` and not a patch: a patch has no way to say "only if nothing
    /// has changed since I looked", and that condition is the entire
    /// correctness argument. Two replicas finding the same expired lease both
    /// send a replace; the API server accepts exactly one and gives the other
    /// a 409.
    async fn write(
        &self,
        mut lease: Lease,
        now: Timestamp,
        transitioned: bool,
    ) -> Result<Held, kube::Error> {
        let mut spec = lease.spec.take().unwrap_or_default();
        spec.holder_identity = Some(self.identity.clone());
        spec.lease_duration_seconds = Some(LEASE_DURATION.as_secs() as i32);
        spec.renew_time = Some(MicroTime(now));
        if transitioned {
            spec.acquire_time = Some(MicroTime(now));
            spec.lease_transitions = Some(spec.lease_transitions.unwrap_or(0) + 1);
        }
        lease.spec = Some(spec);
        // Keep only the fields `replace` needs; sending back a whole object we
        // did not author risks writing someone else's defaults.
        lease.metadata = ObjectMeta {
            name: Some(self.name.clone()),
            resource_version: lease.metadata.resource_version,
            ..Default::default()
        };

        match self
            .api
            .replace(&self.name, &PostParams::default(), &lease)
            .await
        {
            Ok(_) => Ok(Held::Yes { transitioned }),
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(Held::By("another replica".into())),
            Err(e) => Err(e),
        }
    }

    /// Best-effort release on a clean shutdown, so the standby takes over in
    /// milliseconds rather than waiting out the lease.
    ///
    /// Clearing `renewTime` rather than deleting the Lease: the object
    /// carries `leaseTransitions`, which is the only record of how often this
    /// has flapped, and deleting it throws that away for no gain.
    pub async fn release(&self) {
        let patch = serde_json::json!({
            "spec": { "renewTime": null, "holderIdentity": null }
        });
        match self
            .api
            .patch(&self.name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => info!(lease = %self.name, "released the lease"),
            // Not worth failing a shutdown over. The lease expires on its own.
            Err(e) => warn!(lease = %self.name, error = %e, "could not release the lease"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Yes { transitioned: bool },
    By(String),
}

/// Has the holder stopped renewing for longer than the lease allows?
///
/// Measured against *our* clock and the holder's recorded `renewTime`, which
/// means clock skew between the two nodes is skew in this answer. Fifteen
/// seconds of slack absorbs the skew of any cluster whose nodes run NTP, and
/// a cluster whose nodes do not has larger problems than this operator.
///
/// A lease with no `renewTime` is treated as expired: that is what
/// [`Election::release`] leaves behind, and it is also what a half-created
/// lease looks like. Both mean nobody is holding it.
fn expired(spec: &LeaseSpec, now: Timestamp) -> bool {
    let Some(renewed) = spec.renew_time.as_ref() else {
        return true;
    };
    let duration = spec
        .lease_duration_seconds
        .unwrap_or(LEASE_DURATION.as_secs() as i32)
        .max(1) as i64;
    now.as_millisecond() > renewed.0.as_millisecond() + duration * 1_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: i64) -> Timestamp {
        Timestamp::from_millisecond(ms).unwrap()
    }

    fn held_since(ms: i64) -> LeaseSpec {
        LeaseSpec {
            holder_identity: Some("other".into()),
            lease_duration_seconds: Some(15),
            renew_time: Some(MicroTime(at(ms))),
            ..Default::default()
        }
    }

    #[test]
    fn a_freshly_renewed_lease_is_not_expired() {
        assert!(!expired(&held_since(1_000_000), at(1_000_000)));
        assert!(!expired(&held_since(1_000_000), at(1_014_999)));
    }

    #[test]
    fn a_lease_is_expired_once_past_its_duration() {
        assert!(expired(&held_since(1_000_000), at(1_015_001)));
    }

    /// The boundary is worth pinning: an off-by-one here is either a lease
    /// two replicas believe they hold, or one nobody will ever take over.
    #[test]
    fn the_boundary_is_strictly_after_the_duration() {
        assert!(!expired(&held_since(0), at(15_000)));
        assert!(expired(&held_since(0), at(15_001)));
    }

    #[test]
    fn a_released_lease_is_available_immediately() {
        let released = LeaseSpec {
            holder_identity: None,
            renew_time: None,
            ..Default::default()
        };
        assert!(expired(&released, at(0)));
    }

    /// A holder that wrote a nonsense duration should not make the lease
    /// permanent.
    #[test]
    fn a_zero_or_negative_duration_is_clamped_not_trusted() {
        let odd = LeaseSpec {
            lease_duration_seconds: Some(0),
            renew_time: Some(MicroTime(at(0))),
            ..Default::default()
        };
        assert!(expired(&odd, at(1_001)));
        assert!(!expired(&odd, at(500)));
    }

    #[test]
    fn identity_distinguishes_two_runs_of_the_same_pod() {
        let first = Election::identity_for("wagon-operator-abc", at(1_000));
        let second = Election::identity_for("wagon-operator-abc", at(2_000));
        assert_ne!(
            first, second,
            "a restarted pod must not be mistaken for the holder it replaced"
        );
        assert!(first.starts_with("wagon-operator-abc_"));
    }
}
