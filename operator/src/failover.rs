//! Moving leadership of a shard off a node that is gone.
//!
//! # Why the operator may do this when the engine may not
//!
//! Wagon refuses to promote a copy on its own, and `docs/replication.md` says
//! why: a replica that started accepting writes because it could not reach
//! the leader would be a second leader, and two leaders diverge. Deciding
//! safely which of them leads needs agreement among a majority of nodes, and
//! the engine has no component that provides one. So writes to a dead
//! leader's shards fail until a human edits the placement.
//!
//! In Kubernetes that agreement already exists. The API server, over etcd,
//! is the majority, and this operator is leader-elected through a `Lease`
//! (see `leader.rs`): at most one operator process is making this decision
//! at a time, and the API server is what enforces that, not a convention.
//! The same API server is also the thing that *says* a pod is gone, so the
//! input to the decision and the mutual exclusion on acting come from the
//! same consensus. That is the whole of the argument, and it is why this
//! module exists here and not in the engine. Outside Kubernetes, Wagon still
//! has no automatic promotion, and nothing here changes that.
//!
//! # What it will not do
//!
//! The decision is deliberately easy to stop. Anything the operator cannot
//! establish from the API server and the engine together — pods it could not
//! list, a placement the CRD and the engine do not agree on, a node named in
//! a placement that is not a pod of this cluster, a pod it cannot date —
//! blocks the entire pass, with a reason. A late promotion costs a writer
//! some errors. A wrong one costs a cluster its writes.
//!
//! It also never sends `force`. A 409 from wagond means the engine can still
//! reach the leader the operator believed was gone, and the engine is closer
//! to the question than the operator is.

use std::collections::BTreeMap;
use std::time::Duration;

use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::jiff::Timestamp;

use crate::crd::{IndexSpec, ShardLeadership};
use crate::wagond::{LivePlacement, Placement};

/// What the operator knows about one pod, reduced to the facts a promotion
/// turns on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodFacts {
    pub name: String,
    /// The `Ready` condition, as the kubelet last reported it.
    pub ready: bool,
    /// When it stopped being Ready, or was marked for deletion, whichever
    /// happened first.
    ///
    /// `None` means we could not date it, which is treated as not knowing
    /// rather than as a long time: see [`plan`].
    pub since: Option<Timestamp>,
    /// `metadata.deletionTimestamp` is set: this pod is going away and will
    /// not serve again under this identity.
    pub deleting: bool,
    /// `status.phase`, for the message a human reads at 3am.
    pub phase: String,
}

impl PodFacts {
    /// Has this pod been unavailable long enough to move leadership off it?
    ///
    /// # Deleted versus merely not Ready
    ///
    /// Both have to wait out the same grace period, and the clock starts at
    /// whichever came first. That is a deliberate choice between two wrong
    /// alternatives.
    ///
    /// Treating a deleted pod as instantly dead would be wrong because
    /// deleting pods is how a StatefulSet does an ordinary rolling update.
    /// Every upgrade would move leadership off replica 0 within milliseconds
    /// of its termination signal — a leadership change caused by a routine
    /// `kubectl apply`, several times an hour on a busy day.
    ///
    /// Giving a deleted pod a *longer* grace would be wrong in the other
    /// direction: deletion is strictly more information than un-readiness
    /// (the pod is not coming back, only a replacement is), so it cannot
    /// justify waiting longer.
    ///
    /// What deletion does change is the clock's start. A pod that went
    /// un-Ready ten minutes ago and was deleted a second ago is ten minutes
    /// gone, not one second gone, and the earlier of the two timestamps says
    /// so. Without that, a node failure followed by the node controller's
    /// eventual eviction would restart the grace period at exactly the
    /// moment the situation got worse.
    fn gone_for(&self, grace: Duration, now: Timestamp) -> Option<Duration> {
        if self.ready && !self.deleting {
            return None;
        }
        let since = self.since?;
        let elapsed = now.as_millisecond().saturating_sub(since.as_millisecond());
        let elapsed = Duration::from_millis(elapsed.max(0) as u64);
        (elapsed >= grace).then_some(elapsed)
    }

    /// May this pod be promoted to lead a shard? Only a pod the kubelet
    /// calls Ready and that nobody is deleting.
    fn can_lead(&self) -> bool {
        self.ready && !self.deleting
    }
}

/// Reduce a `Pod` to the facts above.
pub fn facts(pod: &Pod) -> PodFacts {
    let name = pod.metadata.name.clone().unwrap_or_default();
    let deleting = pod.metadata.deletion_timestamp.is_some();
    let deleted_at = pod.metadata.deletion_timestamp.as_ref().map(|t| t.0);

    let condition = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .and_then(|c| c.iter().find(|c| c.type_ == "Ready"));

    let ready = condition.map(|c| c.status == "True").unwrap_or(false);
    // The condition's own transition time, not our clock: it is the moment
    // the kubelet recorded, so a reconcile that ran late does not shorten
    // the grace period, and an operator that has just started up does not
    // think every unhealthy pod became unhealthy when it booted.
    let went_unready = condition
        .filter(|_| !ready)
        .and_then(|c| c.last_transition_time.as_ref())
        .map(|t| t.0);

    let since = match (went_unready, deleted_at) {
        (Some(a), Some(b)) => Some(if a <= b { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        // A pod with no Ready condition at all has only just been created,
        // and `phase` is Pending. We have nothing to date it by and we say
        // so rather than guessing.
        (None, None) => None,
    };

    PodFacts {
        name,
        ready,
        since,
        deleting,
        phase: pod
            .status
            .as_ref()
            .and_then(|s| s.phase.clone())
            .unwrap_or_else(|| "Unknown".to_string()),
    }
}

/// The pods of this cluster, or the reason we do not know them.
///
/// A `Result`-shaped argument rather than a list, because "I could not ask"
/// and "I asked and there are none" have to reach the decision as different
/// things, and a `Vec` cannot carry the difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pods<'a> {
    Listed(&'a [PodFacts]),
    Unknown(String),
}

/// One index's placement, as the CRD declares it and as the engine runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexPlacement {
    pub index: String,
    /// `shard_nodes` out of the declared `spec.indices[].schema`.
    pub declared: Option<Placement>,
    /// `shard_nodes` out of `GET /v1/indices/{index}`.
    pub live: LivePlacement,
}

/// A promotion the operator intends to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promotion {
    pub index: String,
    pub shard: u32,
    /// The node that was leading and is gone.
    pub from: String,
    /// The node we will ask to take over.
    pub to: String,
    /// Why we think `from` is gone, in a sentence an operator can read.
    pub because: String,
}

/// A shard whose leader is gone and that has no live copy to take over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stranded {
    pub index: String,
    pub shard: u32,
    pub from: String,
    pub reason: String,
}

/// What one pass decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub promotions: Vec<Promotion>,
    pub stranded: Vec<Stranded>,
    /// Set when the operator could not establish something it needs. When
    /// this is set the other two are empty, and nothing is done at all.
    pub blocked: Option<String>,
}

impl Plan {
    /// Do nothing this pass, and say why.
    pub fn blocked(reason: impl Into<String>) -> Plan {
        Plan {
            blocked: Some(reason.into()),
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.promotions.is_empty() && self.stranded.is_empty() && self.blocked.is_none()
    }
}

/// Decide what to promote.
///
/// Pure: everything it needs is an argument, so every branch below is
/// reachable from a test without a cluster, a client or a clock.
///
/// `known` is `status.shardLeaders` — the operator's record of promotions it
/// has already made. It is what stops a returning pod from being promoted
/// back to, and what lets a later pass notice that the *current* leader of a
/// shard, which is not the one the placement names first, has itself died.
pub fn plan(
    indices: &[IndexPlacement],
    pods: Pods<'_>,
    known: &[ShardLeadership],
    grace: Duration,
    now: Timestamp,
) -> Plan {
    let pods = match pods {
        Pods::Listed(pods) => pods,
        // The first and most important refusal. Every judgement below rests
        // on knowing which pods are alive, and an empty list looks exactly
        // like a cluster where every node is gone -- which is the input that
        // would promote everything at once.
        Pods::Unknown(why) => {
            return Plan::blocked(format!(
                "the operator could not establish which pods are alive ({why}), and an \
                 unanswered list looks exactly like a cluster where every node has died. \
                 Nothing was promoted."
            ))
        }
    };
    let by_name: BTreeMap<&str, &PodFacts> = pods.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut out = Plan::default();

    for index in indices {
        let placement = match effective_placement(index) {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(why) => return Plan::blocked(why),
        };

        for node in placement.nodes() {
            if !by_name.contains_key(node) {
                return Plan::blocked(format!(
                    "index {} places a shard on node {node:?}, which is not a pod of this \
                     cluster. A wagond node's id is its pod name, so either the placement \
                     names a node that no longer exists or it names something this operator \
                     does not manage. Nothing will be promoted until the two agree.",
                    index.index
                ));
            }
        }

        for shard in 0..placement.shards() {
            let copies = placement.copies(shard);
            if copies.len() < 2 {
                // One copy is not a replication topology. There is nowhere
                // for the shard to go, and saying so on every pass of every
                // unreplicated index would drown the real cases.
                continue;
            }
            let leader = leader_of(&index.index, shard as u32, copies, known);
            let Some(facts) = by_name.get(leader) else {
                // Unreachable: every name was checked above. Blocking rather
                // than `unwrap` keeps the invariant local to this loop.
                return Plan::blocked(format!("no pod named {leader:?}"));
            };

            if !facts.ready && facts.since.is_none() {
                return Plan::blocked(format!(
                    "pod {} is not Ready and carries no timestamp saying since when, so the \
                     operator cannot tell whether it has been gone for two seconds or two \
                     hours. Nothing will be promoted this pass.",
                    facts.name
                ));
            }

            let Some(elapsed) = facts.gone_for(grace, now) else {
                continue;
            };

            let successor = copies
                .iter()
                .filter(|c| c.as_str() != leader)
                .find(|c| by_name.get(c.as_str()).is_some_and(|p| p.can_lead()));

            let because = format!(
                "pod {} has been {} for {}s (phase {}), longer than the {}s failover grace \
                 period",
                facts.name,
                if facts.deleting {
                    "deleted"
                } else {
                    "not Ready"
                },
                elapsed.as_secs(),
                facts.phase,
                grace.as_secs()
            );

            match successor {
                Some(to) => out.promotions.push(Promotion {
                    index: index.index.clone(),
                    shard: shard as u32,
                    from: leader.to_string(),
                    to: to.clone(),
                    because,
                }),
                // Not a promotion that failed: a shard with no live copy at
                // all. Reads of it are failing too, and no amount of
                // promotion fixes that.
                None => out.stranded.push(Stranded {
                    index: index.index.clone(),
                    shard: shard as u32,
                    from: leader.to_string(),
                    reason: format!(
                        "{because}, and no other copy of this shard is Ready. The shard is \
                         serving neither reads nor writes; promoting cannot help and the \
                         operator will not pretend otherwise."
                    ),
                }),
            }
        }
    }

    out
}

/// The placement to act on, having checked that the two sources agree.
///
/// `Ok(None)` means there is nothing to do for this index: it names no nodes,
/// or the engine does not have it yet.
///
/// # What "agree" means, and what it deliberately ignores
///
/// Shard count and the *set* of copies per shard must match. Their **order**
/// must not, and that is the point: the order is which node leads, and a
/// promotion is exactly a change to it. Promoting rotates the shard's copy
/// list, persists it and propagates it to the peers, so after the first
/// failover the live order and the declared order differ forever — and an
/// operator that called that a disagreement would block itself permanently
/// the first time it worked.
///
/// Membership is the part worth checking, because membership is what a
/// promotion decision reads: the operator will only ever promote a node that
/// the engine already holds a copy on, and this is the check that guarantees
/// it.
fn effective_placement(index: &IndexPlacement) -> Result<Option<Placement>, String> {
    let live = match &index.live {
        LivePlacement::Absent => return Ok(None),
        LivePlacement::Known(live) => live.clone(),
    };

    match (&index.declared, &live) {
        (Some(declared), Some(live)) => {
            if let Some(why) = disagreement(declared, live) {
                return Err(format!(
                    "the declared placement of index {} and the one wagond is running do not \
                     agree: {why}. The operator will not move leadership on a placement it \
                     cannot verify — reconcile the two first.",
                    index.index
                ));
            }
            // The live one, because it is what the engine is actually
            // serving, and because its order may already carry a promotion.
            Ok(Some(live.clone()))
        }
        // Declared but not live, or live but not declared. Either way the
        // two disagree about whether this index is placed at all, which is
        // the same class of problem.
        (Some(_), None) | (None, Some(_)) => Err(format!(
            "index {} names nodes in one of the declared schema and the running schema but \
             not the other. The operator will not move leadership on a placement it cannot \
             verify.",
            index.index
        )),
        (None, None) => Ok(None),
    }
}

fn disagreement(declared: &Placement, live: &Placement) -> Option<String> {
    if declared.shards() != live.shards() {
        return Some(format!(
            "the schema declares {} shard(s) and wagond is running {}",
            declared.shards(),
            live.shards()
        ));
    }
    for shard in 0..declared.shards() {
        let mut a: Vec<&String> = declared.copies(shard).iter().collect();
        let mut b: Vec<&String> = live.copies(shard).iter().collect();
        a.sort();
        b.sort();
        if a != b {
            return Some(format!(
                "shard {shard} is declared on {:?} and running on {:?}",
                declared.copies(shard),
                live.copies(shard)
            ));
        }
    }
    None
}

/// Who leads this shard right now.
///
/// The placement's first entry is the leader until something changes it, and
/// the only thing that changes it is a promotion — which rotates the copy
/// list, persists it, and propagates it to the peers. So the *live* order is
/// authoritative, and this could read it alone.
///
/// It does not, and the reason is the one node guaranteed to have missed
/// that propagation: the one that was down when the promotion happened.
/// When it comes back it reads its own `schemas/{name}.json` off disk, which
/// still names it first. The operator asks whichever replica answers first
/// for the live placement, and that can be this one. Reading the live order
/// alone would then say the returned node leads the shard — and if the node
/// that really leads it died next, the operator would see a Ready leader and
/// do nothing while writes failed. `a_returning_node_is_not_promoted_back_
/// and_does_not_flap` is that sequence.
///
/// So `status.shardLeaders` wins: it is the operator's record of a promotion
/// it made and got an answer for, and it is written to an object that does
/// not go down with a pod.
///
/// A recorded leader that is no longer one of the shard's copies is ignored:
/// somebody has edited the placement since, and the record is about a
/// topology that no longer exists.
fn leader_of<'a>(
    index: &str,
    shard: u32,
    copies: &'a [String],
    known: &'a [ShardLeadership],
) -> &'a str {
    known
        .iter()
        .find(|k| k.index == index && k.shard == shard)
        .map(|k| k.to.as_str())
        .filter(|to| copies.iter().any(|c| c == to))
        .unwrap_or_else(|| copies.first().map(String::as_str).unwrap_or_default())
}

/// `shard_nodes` out of a declared `spec.indices[].schema` string.
///
/// A schema the operator cannot parse blocks the pass rather than being
/// skipped. The whole mechanism rests on knowing where the shards are, and
/// "I could not read one of the schemas, so I acted on the others" is how
/// you promote against a placement you have not seen.
pub fn declared_placement(index: &str, schema: &str) -> Result<Option<Placement>, String> {
    #[derive(serde::Deserialize)]
    struct SchemaPart {
        #[serde(default)]
        shard_nodes: Option<Placement>,
    }
    serde_json::from_str::<SchemaPart>(schema)
        .map(|s| s.shard_nodes)
        .map_err(|e| {
            format!(
                "the declared schema for index {index} is not JSON the operator can read \
                 ({e}), so it cannot tell where that index's shards are. Nothing will be \
                 promoted until it parses."
            )
        })
}

/// Something worth putting on the `WagonCluster` as a Kubernetes Event.
///
/// The wording lives here rather than in the controller because it is part
/// of the decision: whoever changes what the operator does to a cluster's
/// leadership should be changing the sentence that wakes someone up in the
/// same edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    pub warning: bool,
    pub reason: &'static str,
    pub action: &'static str,
    pub note: String,
}

/// What one pass actually did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// Why nothing was attempted, if nothing was.
    pub blocked: Option<String>,
    /// Shards whose leadership moved, for `status.shardLeaders`.
    pub promoted: Vec<ShardLeadership>,
    /// Promotions wagond refused, in its own words. A 409 is the important
    /// one: the engine can still reach the leader we thought was gone.
    pub refused: Vec<String>,
    /// Promotions we could not even ask for.
    pub failed: Vec<String>,
    /// Shards with no live copy at all.
    pub stranded: Vec<String>,
    /// Events for the controller to publish.
    pub events: Vec<Announcement>,
}

impl Report {
    /// Did this pass leave something a human has to look at?
    pub fn unhealthy(&self) -> bool {
        self.blocked.is_some()
            || !self.refused.is_empty()
            || !self.failed.is_empty()
            || !self.stranded.is_empty()
    }
}

/// Carry out a plan: one `POST /v1/_cluster/promote` per promotion, to the
/// node being promoted.
///
/// `address` turns a node id — which is a pod name — into something to
/// connect to. It is an argument so that this is testable against a stub
/// listener instead of cluster DNS.
pub async fn execute<F>(plan: &Plan, address: F, now: &str) -> Report
where
    F: Fn(&str) -> crate::wagond::Node,
{
    let mut report = Report::default();

    if let Some(why) = &plan.blocked {
        report.blocked = Some(why.clone());
        report.events.push(Announcement {
            warning: true,
            reason: "FailoverBlocked",
            action: "Promote",
            note: format!("No shard leadership was changed. {why}"),
        });
        return report;
    }

    for stranded in &plan.stranded {
        let line = format!(
            "{} shard {} (led by {}): {}",
            stranded.index, stranded.shard, stranded.from, stranded.reason
        );
        report.events.push(Announcement {
            warning: true,
            reason: "ShardWithoutLiveCopy",
            action: "Promote",
            note: line.clone(),
        });
        report.stranded.push(line);
    }

    for promotion in &plan.promotions {
        let node = address(&promotion.to);
        match node.promote(&promotion.index, promotion.shard).await {
            Ok(crate::wagond::Promoted::Done(response)) => {
                let promoted = response
                    .promoted
                    .iter()
                    .find(|p| p.index == promotion.index && p.shard == promotion.shard);
                let epoch = promoted.and_then(|p| p.epoch);
                let skipped = response
                    .skipped
                    .iter()
                    .find(|s| s.index == promotion.index && s.shard == promotion.shard);

                // An answer that mentions the shard in neither list is an
                // answer about something else. Recording it would put a
                // leader in `status.shardLeaders` on no evidence, and that
                // record is what later passes trust instead of the
                // placement — so a wrong row there is a shard the operator
                // stops watching.
                if promoted.is_none() && skipped.is_none() {
                    let line = format!(
                        "{} shard {}: {} answered the promotion without mentioning the \
                         shard, so the operator cannot tell whether it leads it now",
                        promotion.index, promotion.shard, promotion.to
                    );
                    report.events.push(Announcement {
                        warning: true,
                        reason: "PromotionFailed",
                        action: "Promote",
                        note: line.clone(),
                    });
                    report.failed.push(line);
                    continue;
                }

                // Both remaining answers mean the same thing afterwards:
                // `to` leads this shard. A skip is how wagond reports a shard
                // this node already led, which is what makes the call safe
                // to repeat — and repeat it must, because the pass that
                // promoted may have died before writing the status.
                report.promoted.push(ShardLeadership {
                    index: promotion.index.clone(),
                    shard: promotion.shard,
                    from: promotion.from.clone(),
                    to: promotion.to.clone(),
                    at: now.to_string(),
                    epoch,
                });
                report.events.push(Announcement {
                    warning: false,
                    reason: "ShardPromoted",
                    action: "Promote",
                    note: match skipped {
                        Some(s) => format!(
                            "{} shard {} already led by {}: {}. {}",
                            promotion.index,
                            promotion.shard,
                            promotion.to,
                            s.reason,
                            promotion.because
                        ),
                        None => format!(
                            "{} shard {} now led by {} instead of {}{}. {}. Writes to this \
                             shard work again; {} will step down when it returns, because \
                             its leadership epoch is older.",
                            promotion.index,
                            promotion.shard,
                            promotion.to,
                            promotion.from,
                            epoch.map(|e| format!(" at epoch {e}")).unwrap_or_default(),
                            promotion.because,
                            promotion.from,
                        ),
                    },
                });
            }
            Ok(crate::wagond::Promoted::Refused { status, message }) => {
                let line = format!(
                    "{} shard {}: {} refused to take over from {} ({status}): {message}",
                    promotion.index, promotion.shard, promotion.to, promotion.from
                );
                report.events.push(Announcement {
                    warning: true,
                    reason: if status == 409 {
                        "PromotionWouldSplit"
                    } else {
                        "PromotionRefused"
                    },
                    action: "Promote",
                    note: if status == 409 {
                        format!(
                            "{line}. wagond can still reach the current leader, so promoting \
                             here would make a second one. The operator will not override \
                             that and does not send force; if the leader really is gone, \
                             promote by hand once you are sure."
                        )
                    } else {
                        line.clone()
                    },
                });
                report.refused.push(line);
            }
            Err(e) => {
                let line = format!(
                    "{} shard {}: could not ask {} to take over from {}: {e}",
                    promotion.index, promotion.shard, promotion.to, promotion.from
                );
                report.events.push(Announcement {
                    warning: true,
                    reason: "PromotionFailed",
                    action: "Promote",
                    note: line.clone(),
                });
                report.failed.push(line);
            }
        }
    }

    report
}

/// One whole failover pass: read the declared placements, ask the engine what
/// it is actually running, decide, and carry the decision out.
///
/// Everything that has to come from outside is an argument, which is the only
/// reason this can be tested at all. In particular `address` turns a node id —
/// which is a pod name — into something to connect to, exactly as [`execute`]
/// takes it: a test points both at a stub listener and cluster DNS never comes
/// into it. The controller supplies the pod list, because listing pods is the
/// Kubernetes half and belongs with the client; `Err` here is "the list did
/// not come back", which is a refusal to act rather than an empty cluster.
///
/// The order below is the order of increasing commitment: parse what the CRD
/// says, work out who is alive, ask wagond what it is running, and only then
/// decide. A step that cannot answer stops the pass with a reason rather than
/// letting the next one guess.
pub async fn run<F>(
    indices: &[IndexSpec],
    pods: Result<Vec<PodFacts>, String>,
    known: &[ShardLeadership],
    grace: Duration,
    now: Timestamp,
    address: F,
) -> Report
where
    F: Fn(&str) -> crate::wagond::Node,
{
    let stamp = now.to_string();

    // What the CRD says about placement. An index with no `shard_nodes` is not
    // placed and cannot fail over; a cluster where none of them are placed
    // costs us no requests at all.
    let mut declared = Vec::new();
    for index in indices {
        match declared_placement(&index.name, &index.schema) {
            Ok(Some(placement)) => declared.push((index.name.clone(), placement)),
            Ok(None) => {}
            Err(why) => return execute(&Plan::blocked(why), &address, &stamp).await,
        }
    }
    if declared.is_empty() {
        return Report::default();
    }

    let facts = match pods {
        Ok(facts) => facts,
        // Straight into the planner as `Unknown` rather than refused here: the
        // refusal to act on a list we did not get is part of the decision, and
        // belongs where the decision is tested.
        Err(why) => {
            let plan = plan(&[], Pods::Unknown(why), &[], grace, now);
            return execute(&plan, &address, &stamp).await;
        }
    };

    // What wagond is actually running, which is the thing a promotion would act
    // on. Asked of any serving replica; they all read the same schema files, so
    // a replica that answers is a replica whose view is current.
    let serving: Vec<crate::wagond::Node> = facts
        .iter()
        .filter(|p| p.ready && !p.deleting)
        .map(|p| address(&p.name))
        .collect();

    let mut placements = Vec::with_capacity(declared.len());
    for (name, placement) in declared {
        let mut live = None;
        let mut last_error = None;
        for node in &serving {
            match node.placement(&name).await {
                Ok(answer) => {
                    live = Some(answer);
                    break;
                }
                Err(e) => last_error = Some(e.to_string()),
            }
        }
        let Some(live) = live else {
            let why = format!(
                "no serving replica would tell the operator where index {name}'s shards \
                 are{}, so it cannot check the declared placement against the running \
                 one. Nothing was promoted.",
                last_error
                    .map(|e| format!(" (last error: {e})"))
                    .unwrap_or_else(|| " (none are serving)".to_string())
            );
            return execute(&Plan::blocked(why), &address, &stamp).await;
        };
        if live == LivePlacement::Absent {
            continue;
        }
        placements.push(IndexPlacement {
            index: name,
            declared: Some(placement),
            live,
        });
    }

    let plan = plan(&placements, Pods::Listed(&facts), known, grace, now);
    execute(&plan, &address, &stamp).await
}

/// Fold this pass's promotions into the table already in `status`.
///
/// One entry per shard, replaced rather than appended: the field says who
/// leads what now, and an append-only list would grow without bound on a
/// cluster that flaps.
pub fn merge_leaders(
    existing: &[ShardLeadership],
    fresh: Vec<ShardLeadership>,
) -> Vec<ShardLeadership> {
    let mut out: Vec<ShardLeadership> = existing.to_vec();
    for entry in fresh {
        match out
            .iter_mut()
            .find(|e| e.index == entry.index && e.shard == entry.shard)
        {
            Some(slot) => *slot = entry,
            None => out.push(entry),
        }
    }
    out.sort_by(|a, b| (&a.index, a.shard).cmp(&(&b.index, b.shard)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{PodCondition, PodStatus};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};

    const GRACE: Duration = Duration::from_secs(120);

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).unwrap()
    }

    /// Now, in every test below. Far enough from zero that "a pod that went
    /// un-Ready an hour ago" is expressible.
    const NOW: i64 = 1_000_000;

    fn ready(name: &str) -> PodFacts {
        PodFacts {
            name: name.into(),
            ready: true,
            since: None,
            deleting: false,
            phase: "Running".into(),
        }
    }

    fn unready_since(name: &str, secs_ago: i64) -> PodFacts {
        PodFacts {
            name: name.into(),
            ready: false,
            since: Some(at(NOW - secs_ago)),
            deleting: false,
            phase: "Running".into(),
        }
    }

    fn mirrored(index: &str) -> IndexPlacement {
        let p = Placement::Replicated(vec![
            vec!["demo-0".into(), "demo-1".into()],
            vec!["demo-1".into(), "demo-0".into()],
        ]);
        IndexPlacement {
            index: index.into(),
            declared: Some(p.clone()),
            live: LivePlacement::Known(Some(p)),
        }
    }

    // ------------------------------------------------------- the grace period

    /// The headline rule. A single failed probe, or a pod that has been down
    /// for a minute, must not move leadership: the pod the operator would
    /// promote away from is usually back before the promotion would have
    /// finished.
    #[test]
    fn a_leader_that_has_only_just_gone_is_left_alone() {
        let pods = [unready_since("demo-0", 119), ready("demo-1")];
        let p = plan(
            &[mirrored("posts")],
            Pods::Listed(&pods),
            &[],
            GRACE,
            at(NOW),
        );
        assert_eq!(p, Plan::default(), "nothing should happen yet");
    }

    #[test]
    fn the_boundary_is_at_the_grace_period_itself() {
        let just_under = [unready_since("demo-0", 119), ready("demo-1")];
        assert!(plan(
            &[mirrored("posts")],
            Pods::Listed(&just_under),
            &[],
            GRACE,
            at(NOW)
        )
        .is_empty());

        let exactly = [unready_since("demo-0", 120), ready("demo-1")];
        assert_eq!(
            plan(
                &[mirrored("posts")],
                Pods::Listed(&exactly),
                &[],
                GRACE,
                at(NOW)
            )
            .promotions
            .len(),
            1
        );
    }

    /// A pod being deleted is the normal middle of a rolling update. It gets
    /// the same grace as any other, or every `kubectl apply` would move
    /// leadership.
    #[test]
    fn a_pod_that_is_merely_being_deleted_is_not_immediately_dead() {
        let pods = [
            PodFacts {
                deleting: true,
                since: Some(at(NOW - 5)),
                ..ready("demo-0")
            },
            ready("demo-1"),
        ];
        assert!(plan(
            &[mirrored("posts")],
            Pods::Listed(&pods),
            &[],
            GRACE,
            at(NOW)
        )
        .is_empty());
    }

    /// Deletion must not restart the clock on a pod that was already gone.
    #[test]
    fn deletion_does_not_reset_the_clock_on_a_pod_that_was_already_unready() {
        let pod = PodFacts {
            deleting: true,
            ..unready_since("demo-0", 600)
        };
        assert!(pod.gone_for(GRACE, at(NOW)).is_some());
    }

    // ---------------------------------------------------- choosing a successor

    #[test]
    fn a_dead_leader_hands_its_shard_to_the_next_ready_copy() {
        let pods = [unready_since("demo-0", 600), ready("demo-1")];
        let p = plan(
            &[mirrored("posts")],
            Pods::Listed(&pods),
            &[],
            GRACE,
            at(NOW),
        );

        assert!(p.blocked.is_none(), "{p:?}");
        assert!(p.stranded.is_empty(), "{p:?}");
        // Shard 0 only: demo-1 leads shard 1 and is alive.
        assert_eq!(p.promotions.len(), 1, "{p:?}");
        let promotion = &p.promotions[0];
        assert_eq!(promotion.index, "posts");
        assert_eq!(promotion.shard, 0);
        assert_eq!(promotion.from, "demo-0");
        assert_eq!(promotion.to, "demo-1");
        assert!(promotion.because.contains("600s"), "{promotion:?}");
    }

    /// Order in the placement is the tie-break, and it has to be the
    /// *placement's* order rather than anything the operator makes up: every
    /// node reads the same schema, so a successor chosen this way is the one
    /// the rest of the cluster would have chosen too.
    #[test]
    fn the_successor_is_the_next_ready_copy_in_placement_order() {
        let p = Placement::Replicated(vec![vec![
            "demo-0".into(),
            "demo-1".into(),
            "demo-2".into(),
        ]]);
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(p.clone()),
            live: LivePlacement::Known(Some(p)),
        };
        let pods = [
            unready_since("demo-0", 600),
            unready_since("demo-1", 600),
            ready("demo-2"),
        ];
        let plan = plan(&[index], Pods::Listed(&pods), &[], GRACE, at(NOW));
        assert_eq!(plan.promotions.len(), 1, "{plan:?}");
        assert_eq!(plan.promotions[0].to, "demo-2", "demo-1 is not Ready");
    }

    /// A shard with no live copy is a red cluster. The operator must say so
    /// and must not invent a promotion that cannot help.
    #[test]
    fn a_shard_with_no_live_copy_is_reported_and_not_promoted() {
        let pods = [unready_since("demo-0", 600), unready_since("demo-1", 600)];
        let p = plan(
            &[mirrored("posts")],
            Pods::Listed(&pods),
            &[],
            GRACE,
            at(NOW),
        );

        assert!(p.promotions.is_empty(), "{p:?}");
        assert_eq!(p.stranded.len(), 2, "both shards are stranded: {p:?}");
        assert!(p.stranded[0].reason.contains("no other copy"), "{p:?}");
    }

    #[test]
    fn an_unreplicated_shard_is_not_a_failover_case() {
        let single = Placement::Single(vec!["demo-0".into(), "demo-1".into()]);
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(single.clone()),
            live: LivePlacement::Known(Some(single)),
        };
        let pods = [unready_since("demo-0", 600), ready("demo-1")];
        assert!(plan(&[index], Pods::Listed(&pods), &[], GRACE, at(NOW)).is_empty());
    }

    // ------------------------------------------------------------- the flap

    /// The case this design is most likely to get wrong. A node goes away,
    /// its shard is promoted elsewhere, and then the StatefulSet brings the
    /// pod back with the old data and a stale epoch.
    ///
    /// The operator must not promote it back. It never promotes *towards*
    /// the placement's first entry — only away from a leader that is gone —
    /// so a returning pod is simply a Ready pod leading nothing, and the
    /// engine's epoch fences whatever it tries to push.
    #[test]
    fn a_returning_node_is_not_promoted_back_and_does_not_flap() {
        let index = mirrored("posts");

        // 1. demo-0 dies. Shard 0 moves to demo-1.
        let dead = [unready_since("demo-0", 600), ready("demo-1")];
        let first = plan(
            std::slice::from_ref(&index),
            Pods::Listed(&dead),
            &[],
            GRACE,
            at(NOW),
        );
        assert_eq!(first.promotions.len(), 1);
        assert_eq!(first.promotions[0].to, "demo-1");

        // 2. The operator records it, as the controller does.
        let known = [ShardLeadership {
            index: "posts".into(),
            shard: 0,
            from: "demo-0".into(),
            to: "demo-1".into(),
            at: "2026-12-14T00:00:00Z".into(),
            epoch: Some(3),
        }];

        // 3. While demo-0 is still down, the next pass must not promote
        //    again: demo-1 already leads shard 0.
        let again = plan(
            std::slice::from_ref(&index),
            Pods::Listed(&dead),
            &known,
            GRACE,
            at(NOW),
        );
        assert!(
            again.is_empty(),
            "no second promotion of the same shard: {again:?}"
        );

        // 4. demo-0 comes back. Nothing happens at all — not a promotion
        //    back, not a promotion away.
        let back = [ready("demo-0"), ready("demo-1")];
        let returned = plan(
            std::slice::from_ref(&index),
            Pods::Listed(&back),
            &known,
            GRACE,
            at(NOW),
        );
        assert!(
            returned.is_empty(),
            "a returning pod must not flap: {returned:?}"
        );

        // 5. And the record is load-bearing: if demo-1 now dies, the shard
        //    it took over has to move back to the node that is alive. An
        //    operator that only read the placement would think demo-0 still
        //    led shard 0 and would do nothing while writes failed.
        let swapped = [ready("demo-0"), unready_since("demo-1", 600)];
        let p = plan(
            std::slice::from_ref(&index),
            Pods::Listed(&swapped),
            &known,
            GRACE,
            at(NOW),
        );
        let moved: Vec<_> = p.promotions.iter().filter(|p| p.shard == 0).collect();
        assert_eq!(moved.len(), 1, "{p:?}");
        assert_eq!(moved[0].from, "demo-1");
        assert_eq!(moved[0].to, "demo-0");
    }

    /// Promotion rewrites the stored placement and propagates it — to the
    /// peers that are up. The node that was down for the promotion is
    /// exactly the node that missed it, and it comes back reading its own
    /// stale copy off disk, still naming itself first. If the operator asks
    /// *that* node where the shards are, the live order lies.
    ///
    /// This is the whole reason `status.shardLeaders` outranks the live
    /// order rather than the other way round.
    #[test]
    fn a_stale_live_order_from_a_node_that_missed_the_promotion_does_not_win() {
        // demo-0 came back and answered with the placement it had before it
        // died: itself first.
        let stale = Placement::Replicated(vec![vec!["demo-0".into(), "demo-1".into()]]);
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(stale.clone()),
            live: LivePlacement::Known(Some(stale)),
        };
        let known = [ShardLeadership {
            index: "posts".into(),
            shard: 0,
            from: "demo-0".into(),
            to: "demo-1".into(),
            at: "2026-12-14T00:00:00Z".into(),
            epoch: Some(3),
        }];

        // demo-1, which really leads shard 0, has now died. Reading the live
        // order alone would see demo-0 leading and Ready, and do nothing
        // while writes to the shard failed.
        let pods = [ready("demo-0"), unready_since("demo-1", 600)];
        let p = plan(&[index], Pods::Listed(&pods), &known, GRACE, at(NOW));
        assert_eq!(p.promotions.len(), 1, "{p:?}");
        assert_eq!(p.promotions[0].from, "demo-1");
        assert_eq!(p.promotions[0].to, "demo-0");
    }

    /// A record about a node that is no longer a copy is about a topology
    /// that no longer exists, and must not be used.
    #[test]
    fn a_stale_record_naming_a_node_that_is_no_longer_a_copy_is_ignored() {
        let known = [ShardLeadership {
            index: "posts".into(),
            shard: 0,
            from: "demo-0".into(),
            to: "demo-9".into(),
            at: "2026-12-14T00:00:00Z".into(),
            epoch: None,
        }];
        let copies = vec!["demo-0".to_string(), "demo-1".to_string()];
        assert_eq!(leader_of("posts", 0, &copies, &known), "demo-0");
    }

    // ------------------------------------------------------- refusing to act

    #[test]
    fn a_placement_naming_a_node_that_is_not_a_pod_blocks_the_pass() {
        let pods = [ready("demo-0"), ready("demo-1")];
        let p = Placement::Replicated(vec![vec!["demo-0".into(), "elsewhere-7".into()]]);
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(p.clone()),
            live: LivePlacement::Known(Some(p)),
        };
        let plan = plan(&[index], Pods::Listed(&pods), &[], GRACE, at(NOW));
        let why = plan.blocked.expect("blocked");
        assert!(why.contains("elsewhere-7"), "{why}");
        assert!(plan.promotions.is_empty());
    }

    #[test]
    fn a_disagreement_about_placement_blocks_the_pass() {
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(Placement::Replicated(vec![vec![
                "demo-0".into(),
                "demo-1".into(),
            ]])),
            live: LivePlacement::Known(Some(Placement::Replicated(vec![vec![
                "demo-0".into(),
                "demo-2".into(),
            ]]))),
        };
        let pods = [
            unready_since("demo-0", 600),
            ready("demo-1"),
            ready("demo-2"),
        ];
        let why = plan(&[index], Pods::Listed(&pods), &[], GRACE, at(NOW))
            .blocked
            .expect("blocked");
        assert!(why.contains("do not agree"), "{why}");
    }

    /// The one disagreement that is not one. If the engine records a
    /// promotion by reordering the stored placement, every index that has
    /// ever failed over would look like a mismatch — and the operator would
    /// stop working permanently the first time it worked.
    #[test]
    fn a_different_order_is_not_a_disagreement() {
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(Placement::Replicated(vec![vec![
                "demo-0".into(),
                "demo-1".into(),
            ]])),
            live: LivePlacement::Known(Some(Placement::Replicated(vec![vec![
                "demo-1".into(),
                "demo-0".into(),
            ]]))),
        };
        let pods = [ready("demo-0"), ready("demo-1")];
        assert!(plan(&[index], Pods::Listed(&pods), &[], GRACE, at(NOW))
            .blocked
            .is_none());
    }

    /// The live order being authoritative is the point of preferring it: the
    /// engine says demo-1 leads, so a dead demo-0 is not a failover at all.
    #[test]
    fn the_live_order_decides_who_is_leading() {
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(Placement::Replicated(vec![vec![
                "demo-0".into(),
                "demo-1".into(),
            ]])),
            live: LivePlacement::Known(Some(Placement::Replicated(vec![vec![
                "demo-1".into(),
                "demo-0".into(),
            ]]))),
        };
        let pods = [unready_since("demo-0", 600), ready("demo-1")];
        assert!(plan(&[index], Pods::Listed(&pods), &[], GRACE, at(NOW)).is_empty());
    }

    #[test]
    fn an_index_wagond_does_not_have_yet_is_skipped_not_blocked() {
        let index = IndexPlacement {
            index: "posts".into(),
            declared: Some(Placement::Replicated(vec![vec![
                "demo-0".into(),
                "demo-1".into(),
            ]])),
            live: LivePlacement::Absent,
        };
        let pods = [unready_since("demo-0", 600), ready("demo-1")];
        assert!(plan(&[index], Pods::Listed(&pods), &[], GRACE, at(NOW)).is_empty());
    }

    #[test]
    fn a_pod_we_cannot_date_blocks_the_pass_rather_than_being_assumed_dead() {
        let undateable = PodFacts {
            since: None,
            ..unready_since("demo-0", 0)
        };
        let pods = [undateable, ready("demo-1")];
        let why = plan(
            &[mirrored("posts")],
            Pods::Listed(&pods),
            &[],
            GRACE,
            at(NOW),
        )
        .blocked
        .expect("blocked");
        assert!(why.contains("since when"), "{why}");
    }

    #[test]
    fn an_unparseable_declared_schema_is_a_reason_to_stop() {
        let why = declared_placement("posts", "{not json").unwrap_err();
        assert!(why.contains("posts"), "{why}");
        assert!(why.contains("Nothing will be promoted"), "{why}");
    }

    #[test]
    fn a_schema_without_a_placement_is_simply_unplaced() {
        assert_eq!(
            declared_placement("posts", r#"{"name":"posts","shards":1}"#).unwrap(),
            None
        );
        assert_eq!(
            declared_placement("posts", r#"{"shard_nodes":["a","b"]}"#).unwrap(),
            Some(Placement::Single(vec!["a".into(), "b".into()]))
        );
        assert_eq!(
            declared_placement("posts", r#"{"shard_nodes":[["a","b"],["b","a"]]}"#).unwrap(),
            Some(Placement::Replicated(vec![
                vec!["a".into(), "b".into()],
                vec!["b".into(), "a".into()]
            ]))
        );
    }

    /// The refusal that matters most, because the input it refuses looks
    /// exactly like the input that would promote everything: a list with no
    /// live pods in it.
    #[test]
    fn pods_that_could_not_be_listed_block_the_pass() {
        let p = plan(
            &[mirrored("posts")],
            Pods::Unknown("pods is forbidden: User cannot list resource".into()),
            &[],
            GRACE,
            at(NOW),
        );
        let why = p.blocked.expect("blocked");
        assert!(why.contains("forbidden"), "{why}");
        assert!(p.promotions.is_empty());
        assert!(p.stranded.is_empty());
    }

    // ------------------------------------------------------------ carrying out

    fn address_of(stub: &crate::wagond::Node) -> impl Fn(&str) -> crate::wagond::Node + '_ {
        move |_node| stub.clone()
    }

    #[tokio::test]
    async fn carrying_out_a_promotion_records_it_and_announces_it() {
        let s = crate::wagond::tests::stub(vec![(
            "/v1/_cluster/promote",
            hyper::StatusCode::OK,
            r#"{"promoted":[{"index":"posts","shard":0,"epoch":4}],"skipped":[]}"#,
        )])
        .await;

        let plan = Plan {
            promotions: vec![Promotion {
                index: "posts".into(),
                shard: 0,
                from: "demo-0".into(),
                to: "demo-1".into(),
                because: "pod demo-0 has been not Ready for 600s".into(),
            }],
            ..Default::default()
        };
        let report = execute(&plan, address_of(&s.node), "2026-12-14T09:00:00Z").await;

        assert!(!report.unhealthy(), "{report:?}");
        assert_eq!(report.promoted.len(), 1);
        assert_eq!(report.promoted[0].to, "demo-1");
        assert_eq!(report.promoted[0].epoch, Some(4));
        assert_eq!(report.promoted[0].at, "2026-12-14T09:00:00Z");

        // The one thing that must always be announced.
        let event = report
            .events
            .iter()
            .find(|e| e.reason == "ShardPromoted")
            .expect("a promotion emits an Event");
        assert!(!event.warning);
        assert!(event.note.contains("demo-1"), "{}", event.note);
        assert!(event.note.contains("epoch 4"), "{}", event.note);
    }

    /// `status.shardLeaders` is what later passes trust instead of the
    /// placement, so a row written on no evidence is a shard the operator
    /// quietly stops watching.
    #[tokio::test]
    async fn an_answer_that_does_not_mention_the_shard_is_not_a_promotion() {
        let s = crate::wagond::tests::stub(vec![(
            "/v1/_cluster/promote",
            hyper::StatusCode::OK,
            r#"{"promoted":[{"index":"orders","shard":0,"epoch":2}],"skipped":[]}"#,
        )])
        .await;

        let plan = Plan {
            promotions: vec![Promotion {
                index: "posts".into(),
                shard: 0,
                from: "demo-0".into(),
                to: "demo-1".into(),
                because: "because".into(),
            }],
            ..Default::default()
        };
        let report = execute(&plan, address_of(&s.node), "2026-12-14T09:00:00Z").await;
        assert!(report.promoted.is_empty(), "{report:?}");
        assert_eq!(report.failed.len(), 1);
        assert!(report.unhealthy());
    }

    /// The repeat of a promotion whose status write never landed. wagond
    /// skips it, and the operator takes the skip as "you lead it" — which
    /// is the only reading that converges.
    #[tokio::test]
    async fn a_skip_still_records_who_leads() {
        let s = crate::wagond::tests::stub(vec![(
            "/v1/_cluster/promote",
            hyper::StatusCode::OK,
            r#"{"promoted":[],"skipped":[{"index":"posts","shard":0,"reason":"this node already leads shard 0"}]}"#,
        )])
        .await;

        let plan = Plan {
            promotions: vec![Promotion {
                index: "posts".into(),
                shard: 0,
                from: "demo-0".into(),
                to: "demo-1".into(),
                because: "because".into(),
            }],
            ..Default::default()
        };
        let report = execute(&plan, address_of(&s.node), "2026-12-14T09:00:00Z").await;
        assert_eq!(report.promoted.len(), 1, "{report:?}");
        assert_eq!(report.promoted[0].to, "demo-1");
        assert!(!report.unhealthy(), "a skip is not a failure: {report:?}");
        assert!(report.events[0].note.contains("already leads"));
    }

    #[tokio::test]
    async fn a_refusal_is_announced_as_a_warning_and_never_forced() {
        let s = crate::wagond::tests::stub(vec![(
            "/v1/_cluster/promote",
            hyper::StatusCode::CONFLICT,
            r#"{"error":{"type":"conflict","message":"the current leader demo-0 is reachable"}}"#,
        )])
        .await;

        let plan = Plan {
            promotions: vec![Promotion {
                index: "posts".into(),
                shard: 0,
                from: "demo-0".into(),
                to: "demo-1".into(),
                because: "because".into(),
            }],
            ..Default::default()
        };
        let report = execute(&plan, address_of(&s.node), "2026-12-14T09:00:00Z").await;

        assert!(report.promoted.is_empty(), "{report:?}");
        assert_eq!(report.refused.len(), 1);
        assert!(report.unhealthy());
        let event = &report.events[0];
        assert!(event.warning);
        assert_eq!(event.reason, "PromotionWouldSplit");
        assert!(event.note.contains("does not send force"), "{}", event.note);
        // One request, not a retry loop.
        assert_eq!(s.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_blocked_plan_sends_nothing_at_all() {
        let s = crate::wagond::tests::stub(vec![(
            "/v1/_cluster/promote",
            hyper::StatusCode::OK,
            r#"{"promoted":[],"skipped":[]}"#,
        )])
        .await;

        let report = execute(
            &Plan::blocked("the pods could not be listed"),
            address_of(&s.node),
            "2026-12-14T09:00:00Z",
        )
        .await;

        assert_eq!(s.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(report.promoted.is_empty());
        assert_eq!(
            report.blocked.as_deref(),
            Some("the pods could not be listed")
        );
        assert_eq!(report.events.len(), 1);
        assert_eq!(report.events[0].reason, "FailoverBlocked");
    }

    #[tokio::test]
    async fn a_successor_that_cannot_be_reached_is_reported_not_assumed() {
        let plan = Plan {
            promotions: vec![Promotion {
                index: "posts".into(),
                shard: 0,
                from: "demo-0".into(),
                to: "demo-1".into(),
                because: "because".into(),
            }],
            ..Default::default()
        };
        // Nothing listens on port 1, and a refused connection is instant.
        let report = execute(
            &plan,
            |_| crate::wagond::Node {
                host: "127.0.0.1".into(),
                port: 1,
                tls: None,
            },
            "2026-12-14T09:00:00Z",
        )
        .await;

        assert!(
            report.promoted.is_empty(),
            "a failed call must not be recorded as a promotion"
        );
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.events[0].reason, "PromotionFailed");
    }

    #[test]
    fn the_leadership_table_is_one_row_per_shard_not_a_history() {
        let row = |shard: u32, to: &str| ShardLeadership {
            index: "posts".into(),
            shard,
            from: "demo-0".into(),
            to: to.into(),
            at: "2026-12-14T09:00:00Z".into(),
            epoch: None,
        };
        let merged = merge_leaders(
            &[row(0, "demo-1")],
            vec![row(0, "demo-2"), row(1, "demo-1")],
        );
        assert_eq!(merged.len(), 2, "{merged:?}");
        assert_eq!(merged[0].shard, 0);
        assert_eq!(
            merged[0].to, "demo-2",
            "the newer promotion replaces the older"
        );
        assert_eq!(merged[1].shard, 1);
    }

    // ------------------------------------------------- reading a Pod object

    #[test]
    fn pod_facts_come_from_the_ready_condition_and_the_deletion_timestamp() {
        let pod = Pod {
            metadata: ObjectMeta {
                name: Some("demo-0".into()),
                ..Default::default()
            },
            status: Some(PodStatus {
                phase: Some("Running".into()),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".into(),
                    status: "False".into(),
                    last_transition_time: Some(Time(at(NOW - 300))),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let f = facts(&pod);
        assert_eq!(f.name, "demo-0");
        assert!(!f.ready);
        assert!(!f.deleting);
        assert_eq!(f.since, Some(at(NOW - 300)));
        assert_eq!(f.phase, "Running");
    }

    #[test]
    fn a_pod_with_no_conditions_at_all_cannot_be_dated() {
        let pod = Pod {
            metadata: ObjectMeta {
                name: Some("demo-0".into()),
                ..Default::default()
            },
            status: Some(PodStatus {
                phase: Some("Pending".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let f = facts(&pod);
        assert!(!f.ready);
        assert_eq!(f.since, None);
        assert_eq!(f.gone_for(GRACE, at(NOW)), None);
    }

    #[test]
    fn a_deleting_pod_is_dated_from_the_earlier_of_its_two_timestamps() {
        let pod = Pod {
            metadata: ObjectMeta {
                name: Some("demo-0".into()),
                deletion_timestamp: Some(Time(at(NOW - 10))),
                ..Default::default()
            },
            status: Some(PodStatus {
                phase: Some("Running".into()),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".into(),
                    status: "False".into(),
                    last_transition_time: Some(Time(at(NOW - 900))),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let f = facts(&pod);
        assert!(f.deleting);
        assert_eq!(f.since, Some(at(NOW - 900)));
    }

    /// A Ready pod that is being deleted is on its way out and must not be
    /// handed a shard to lead.
    #[test]
    fn a_ready_pod_that_is_terminating_is_not_a_candidate() {
        let pods = [
            unready_since("demo-0", 600),
            PodFacts {
                deleting: true,
                since: Some(at(NOW - 1)),
                ..ready("demo-1")
            },
        ];
        let p = plan(
            &[mirrored("posts")],
            Pods::Listed(&pods),
            &[],
            GRACE,
            at(NOW),
        );
        assert!(p.promotions.is_empty(), "{p:?}");
        assert_eq!(p.stranded.len(), 1, "{p:?}");
    }

    // --------------------------------------------------------- the whole pass

    /// The mirrored placement above, as the CRD declares it and as a stub
    /// wagond answers `GET /v1/indices/posts`.
    const MIRRORED_SCHEMA: &str =
        r#"{"fields":[],"shard_nodes":[["demo-0","demo-1"],["demo-1","demo-0"]]}"#;

    fn declared(name: &str) -> IndexSpec {
        IndexSpec {
            name: name.into(),
            schema: MIRRORED_SCHEMA.into(),
        }
    }

    /// A stub that answers the placement lookup and, if asked, a promotion.
    async fn engine(promote: &'static str) -> crate::wagond::tests::Stub {
        crate::wagond::tests::stub(vec![
            (
                "/v1/indices/posts",
                hyper::StatusCode::OK,
                r#"{"index":"posts","schema":{"fields":[],"shard_nodes":[["demo-0","demo-1"],["demo-1","demo-0"]]}}"#,
            ),
            ("/v1/_cluster/promote", hyper::StatusCode::OK, promote),
        ])
        .await
    }

    /// The steady state, and the one that has to stay cheap: both pods Ready,
    /// nothing to do. A pass that promoted here would move leadership on a
    /// healthy cluster.
    #[tokio::test]
    async fn a_pass_over_a_healthy_cluster_promotes_nothing() {
        let s = engine(r#"{"promoted":[],"skipped":[]}"#).await;
        let report = run(
            &[declared("posts")],
            Ok(vec![ready("demo-0"), ready("demo-1")]),
            &[],
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        assert!(report.promoted.is_empty(), "{report:?}");
        assert!(!report.unhealthy(), "{report:?}");
        assert!(report.events.is_empty(), "{report:?}");
    }

    /// A leader that has been gone for less than the grace period is still
    /// the leader. The pass reads the placement and then does nothing with
    /// it, which is the difference between "patient" and "asleep".
    #[tokio::test]
    async fn a_leader_that_has_only_just_gone_is_left_alone_by_the_whole_pass() {
        let s = engine(r#"{"promoted":[],"skipped":[]}"#).await;
        let report = run(
            &[declared("posts")],
            Ok(vec![unready_since("demo-0", 30), ready("demo-1")]),
            &[],
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        assert!(report.promoted.is_empty(), "{report:?}");
        assert!(!report.unhealthy(), "{report:?}");
        // Asked the engine where the shards are, and did not ask it to
        // promote anything.
        assert_eq!(s.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// Past the grace period, shard 0's leader is gone and demo-1 holds the
    /// other copy. End to end: placement read, decision made, request sent,
    /// answer recorded.
    #[tokio::test]
    async fn a_leader_gone_past_the_grace_period_is_promoted_away_from() {
        let s =
            engine(r#"{"promoted":[{"index":"posts","shard":0,"epoch":7}],"skipped":[]}"#).await;
        let report = run(
            &[declared("posts")],
            Ok(vec![unready_since("demo-0", 600), ready("demo-1")]),
            &[],
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        assert_eq!(report.promoted.len(), 1, "{report:?}");
        let moved = &report.promoted[0];
        assert_eq!(moved.index, "posts");
        assert_eq!(moved.shard, 0);
        assert_eq!(moved.to, "demo-1");
        assert_eq!(moved.epoch, Some(7));
        assert_eq!(moved.at, at(NOW).to_string());
        assert!(report
            .events
            .iter()
            .any(|e| e.reason == "ShardPromoted" && !e.warning));

        // Shard 1 is led by demo-1, which is Ready: it is not touched, and
        // the pass does not become a general reshuffle because one pod died.
        assert!(report.promoted.iter().all(|p| p.shard == 0), "{report:?}");
    }

    /// The pass that follows the one above, with the promotion now in
    /// `status.shardLeaders`. demo-0 is still gone, and it must not be
    /// promoted away from a second time: the shard already moved, and a
    /// second POST would be a promotion with no cause written into the
    /// status as though it had one.
    #[tokio::test]
    async fn a_shard_already_promoted_is_not_promoted_again() {
        let s =
            engine(r#"{"promoted":[{"index":"posts","shard":0,"epoch":8}],"skipped":[]}"#).await;
        let known = vec![ShardLeadership {
            index: "posts".into(),
            shard: 0,
            from: "demo-0".into(),
            to: "demo-1".into(),
            epoch: Some(7),
            at: at(NOW - 600).to_string(),
        }];
        let report = run(
            &[declared("posts")],
            Ok(vec![unready_since("demo-0", 1200), ready("demo-1")]),
            &known,
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        assert!(report.promoted.is_empty(), "{report:?}");
        assert!(!report.unhealthy(), "{report:?}");
        // One call: the placement lookup. Nothing was asked to promote.
        assert_eq!(s.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// Failover is only as safe as the list of who is alive. A list that did
    /// not come back looks exactly like a cluster where everything died, and
    /// the pass has to refuse rather than act on it.
    #[tokio::test]
    async fn a_pod_list_that_did_not_come_back_blocks_the_whole_pass() {
        let s = engine(r#"{"promoted":[],"skipped":[]}"#).await;
        let report = run(
            &[declared("posts")],
            Err("pods is forbidden: User cannot list resource".into()),
            &[],
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        let why = report.blocked.as_deref().expect("blocked");
        assert!(why.contains("forbidden"), "{why}");
        assert!(report.promoted.is_empty());
        assert_eq!(
            s.calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "nothing should have been asked of the engine"
        );
    }

    /// An index the CRD places and no serving replica will answer for. The
    /// operator cannot check the declared placement against the running one,
    /// so it stops — rather than promoting against a placement it has not
    /// seen.
    #[tokio::test]
    async fn a_placement_nobody_will_confirm_blocks_the_pass() {
        // A stub that 500s the lookup: reachable, unhelpful.
        let s = crate::wagond::tests::stub(vec![(
            "/v1/indices/posts",
            hyper::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":{"type":"internal","message":"index lock poisoned"}}"#,
        )])
        .await;
        let report = run(
            &[declared("posts")],
            Ok(vec![ready("demo-0"), ready("demo-1")]),
            &[],
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        let why = report.blocked.as_deref().expect("blocked");
        assert!(why.contains("posts"), "{why}");
        assert!(why.contains("Nothing was promoted"), "{why}");
    }

    /// Nothing placed, nothing asked. A cluster whose indices name no nodes
    /// must not cost a request per reconcile, and must not be reported as a
    /// problem either.
    #[tokio::test]
    async fn an_unplaced_cluster_costs_nothing_and_says_nothing() {
        let s = engine(r#"{"promoted":[],"skipped":[]}"#).await;
        let report = run(
            &[IndexSpec {
                name: "posts".into(),
                schema: r#"{"fields":[]}"#.into(),
            }],
            Ok(vec![unready_since("demo-0", 6000)]),
            &[],
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        assert_eq!(report, Report::default());
        assert_eq!(s.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// A schema the operator cannot parse stops the pass before it asks
    /// anyone anything. "I could not read one of them, so I acted on the
    /// others" is how you promote against a placement you have not seen.
    #[tokio::test]
    async fn an_unreadable_declared_schema_stops_the_pass_before_any_request() {
        let s = engine(r#"{"promoted":[],"skipped":[]}"#).await;
        let report = run(
            &[
                declared("posts"),
                IndexSpec {
                    name: "orders".into(),
                    schema: "{not json".into(),
                },
            ],
            Ok(vec![unready_since("demo-0", 600), ready("demo-1")]),
            &[],
            GRACE,
            at(NOW),
            address_of(&s.node),
        )
        .await;

        let why = report.blocked.as_deref().expect("blocked");
        assert!(why.contains("orders"), "{why}");
        assert!(report.promoted.is_empty());
        assert_eq!(s.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
