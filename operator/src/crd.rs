//! The `WagonCluster` custom resource.
//!
//! # What a WagonCluster is
//!
//! A Wagon cluster is *n* full copies of the same data. There is no consensus
//! protocol and no rebalancing: every replica replays the same ordered write
//! log and holds everything, and `spec.replicas` is simply how many copies
//! you want. The CRD has no shard count and no node list, because an index's
//! own schema carries both — see `shard_nodes` in `docs/replication.md`.
//!
//! Two different things here are called a leader, and it is worth separating
//! them before reading any further:
//!
//! * the **write-log leader**, which is replica 0 because of its ordinal.
//!   This is what `replication.enabled` is about, and nothing in this CRD
//!   changes it;
//! * the **leader of a shard**, which is whichever node an index's
//!   `shard_nodes` names first for that shard. This one *can* be changed,
//!   by `spec.failover`, when the node holding it is gone.
//!
//! The replicas are not quite interchangeable, and this document used to say
//! they were. Exactly one of them appends to the log; the rest read it. That
//! is the whole of the difference, and it exists because two writers on one
//! log is the one thing the design does not survive.
//!
//! # What replication does and does not give you
//!
//! With `replication.enabled`, replicas share one Kafka partition per index.
//! Replica 0 leads and accepts writes; the rest follow and refuse them,
//! saying so rather than forwarding. Reads are served by every replica.
//!
//! Without it, `replicas` above 1 gives you that many independent processes,
//! each with its own private write log, each holding whatever writes it
//! personally received. They do not converge, and nothing in their data says
//! so -- you find out weeks later from someone reporting that search
//! "sometimes" misses a document. The operator refuses that spec with a
//! condition rather than letting it run.
//!
//! # What is still missing
//!
//! Nothing elects a leader. Replica 0 leads because of its ordinal, and a
//! rolling update replaces it last, so there is a window -- the length of one
//! pod restart -- in which no node accepts writes. Writes fail during it.
//! They are not silently dropped, and they are not taken by a second writer:
//! a deposed or not-yet-promoted node's events are fenced by every applier
//! that reads them.
//!
//! Closing that window means promoting a follower before replica 0 goes down,
//! which needs a `Lease` and a controller that watches the rollout. It is not
//! built, and `spec.failover` is **not** it: failover moves the leadership of
//! a *shard*, which is a different thing from which replica appends to the
//! shared write log. `operator/README.md` has the detail.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::ResourceRequirements;
use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Several nodes serving one index, over one Kafka partition per index.
///
/// Replica 0 is the leader and the only node that appends to the log; the
/// rest follow it and refuse writes. Reads are served by all of them.
///
/// There is no election here. Which node leads is decided by its ordinal and
/// nothing changes it, so a rollout has a window -- while replica 0 is being
/// replaced -- during which no node accepts writes. Writes fail during that
/// window; they are not silently dropped, and they are not accepted by a
/// second writer. See `operator/README.md`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReplicationSpec {
    /// Whether replicas share a write log. Off by default.
    #[serde(default)]
    pub enabled: bool,

    /// Kafka or Redpanda brokers, as `host:port`. Required when enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub brokers: Vec<String>,

    /// One topic per index, named `<prefix>.<index>`.
    ///
    /// Must match across the nodes serving the same data, and must not match
    /// another cluster's: two clusters sharing a prefix would read each
    /// other's writes and each think the other's documents were its own.
    #[serde(default = "default_topic_prefix")]
    pub topic_prefix: String,
}

fn default_topic_prefix() -> String {
    "wagon".to_string()
}

// Written out rather than derived. A derived `Default` gives `topic_prefix`
// an empty string, and that value becomes the CRD's own structural default --
// so the API server would stamp `topicPrefix: ""` onto every cluster that
// never mentioned it, and the spec would then be rejected as invalid for a
// field nobody set. serde's `default` attribute does not help: it runs when
// deserializing, which is not when Kubernetes applies a default.
impl Default for ReplicationSpec {
    fn default() -> Self {
        ReplicationSpec {
            enabled: false,
            brokers: Vec::new(),
            topic_prefix: default_topic_prefix(),
        }
    }
}

impl ReplicationSpec {
    /// Why this spec cannot be deployed, if it cannot.
    ///
    /// Returned rather than logged: the controller puts it in a condition, so
    /// `kubectl describe` says what is wrong instead of a pod crash-looping
    /// with the reason three levels down in its logs.
    pub fn problem(&self, replicas: i32) -> Option<String> {
        if self.enabled && self.brokers.iter().all(|b| b.trim().is_empty()) {
            return Some(
                "replication.enabled needs replication.brokers: a follower with no log to \
                 follow refuses every write and never receives any"
                    .to_string(),
            );
        }
        if self.enabled && self.topic_prefix.trim().is_empty() {
            return Some("replication.topicPrefix must not be empty".to_string());
        }
        if !self.enabled && replicas > 1 {
            return Some(format!(
                "replicas is {replicas} but replication is off. Each replica would open its \
                 own private write log and they would diverge on the first write, with \
                 nothing in their data to say they had. Set replication.enabled with \
                 replication.brokers, or run replicas: 1"
            ));
        }
        None
    }
}

/// Automatic promotion of a follower when the node leading a shard is gone.
///
/// Off by default, and that default is not timidity. Changing who leads a
/// shard is the one thing in this operator that can lose a write if it is
/// done wrongly, and an upgrade of the operator must never start doing it to
/// a cluster whose owner did not ask. See `operator/README.md`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailoverSpec {
    /// Whether the operator may promote a copy to lead a shard whose leader
    /// has gone away.
    #[serde(default)]
    pub enabled: bool,

    /// How long a pod must have been un-Ready, or marked for deletion, before
    /// the operator will move leadership off it.
    ///
    /// The default is two minutes. It has to clear, with room to spare, every
    /// way a healthy pod stops answering for a moment: the readiness probe's
    /// own `failureThreshold` (6 x 5s), a container restart, a kubelet
    /// hiccup, and the operator's own 15-second lease handover. It also has
    /// to be short enough that a writer is not down for an hour. Two minutes
    /// is the first round number above all of the former.
    ///
    /// It is *not* above a cold start on a large index: restoring a snapshot
    /// and replaying the log can take longer than this, and the pod is
    /// un-Ready for all of it (the generated `startupProbe` allows ten
    /// minutes). So on a cluster whose replay takes minutes, a rolling update
    /// will move leadership off replica 0 while it restarts. That is safe —
    /// the epoch fences the old leader — but it is surprising, and the way to
    /// not be surprised is to set this above your replay time.
    #[serde(default = "default_grace_period_seconds")]
    pub grace_period_seconds: u64,
}

fn default_grace_period_seconds() -> u64 {
    120
}

// Written out rather than derived, for the same reason `ReplicationSpec`'s is:
// a derived `Default` would make 0 the structural default in the CRD, and the
// API server would then stamp `gracePeriodSeconds: 0` onto every cluster that
// never mentioned failover — turning the safety margin off on clusters whose
// owners never typed the field.
impl Default for FailoverSpec {
    fn default() -> Self {
        FailoverSpec {
            enabled: false,
            grace_period_seconds: default_grace_period_seconds(),
        }
    }
}

impl FailoverSpec {
    pub fn grace_period(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.grace_period_seconds)
    }
}

/// Desired state of a Wagon deployment.
// clippy sees the repeated `type_ = ...` inside separate `printcolumn(...)`
// groups as one attribute written twice. They are distinct columns.
#[allow(clippy::duplicated_attributes)]
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "wagon.sh",
    version = "v1alpha1",
    kind = "WagonCluster",
    plural = "wagonclusters",
    singular = "wagoncluster",
    shortname = "wagon",
    namespaced,
    status = "WagonClusterStatus",
    derive = "PartialEq",
    doc = "A Wagon search deployment: N interchangeable full copies of one dataset.",
    printcolumn(
        name = "Desired",
        type_ = "integer",
        json_path = ".spec.replicas",
        description = "Requested full copies"
    ),
    printcolumn(
        name = "Ready",
        type_ = "integer",
        json_path = ".status.readyReplicas",
        description = "Copies passing /readyz"
    ),
    printcolumn(name = "Phase", type_ = "string", json_path = ".status.phase"),
    printcolumn(
        name = "Image",
        type_ = "string",
        json_path = ".spec.image",
        priority = "1"
    ),
    printcolumn(
        name = "Age",
        type_ = "date",
        json_path = ".metadata.creationTimestamp"
    )
)]
#[serde(rename_all = "camelCase")]
pub struct WagonClusterSpec {
    /// Number of full copies to run. Scaling this is the *entire* scale-out
    /// story: a new replica restores the latest snapshot and replays the log.
    /// Nothing is moved off the existing replicas and nothing is rebalanced.
    ///
    /// See the module docs: with the v0.1 local-WAL-only build, anything above
    /// 1 does not converge.
    #[serde(default = "default_replicas")]
    pub replicas: i32,

    /// Container image repository, without a tag.
    #[serde(default = "default_image")]
    pub image: String,

    /// Image tag, i.e. the wagond version to run.
    #[serde(default = "default_version")]
    pub version: String,

    /// Image pull policy. Defaults to `IfNotPresent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_pull_policy: Option<String>,

    /// Per-replica persistent storage for the data directory: index segments,
    /// the WAL and the local snapshot staging area.
    #[serde(default)]
    pub storage: StorageSpec,

    /// Container resource requests and limits, passed through verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,

    /// Replication: several nodes serving one index over one shared log.
    ///
    /// Off means exactly one node. With it off, `replicas` above 1 gives you
    /// that many independent processes, each with its own private write log,
    /// each fed by whatever writes it personally received. They do not
    /// converge, and nothing in their data says so.
    #[serde(default)]
    pub replication: ReplicationSpec,

    /// wagond runtime configuration. Rendered into a ConfigMap and consumed as
    /// `WAGON_*` environment variables.
    #[serde(default)]
    pub config: ConfigSpec,

    /// Index schemas that should exist on this cluster.
    ///
    /// The operator renders these into the ConfigMap at `indices/<name>.json`
    /// *and* applies them to every serving replica with
    /// `PUT /v1/indices/{name}`. An index that is declared and absent is
    /// created; one that already exists with the same schema is left alone.
    ///
    /// It will not change an index that exists with a *different* schema:
    /// wagond refuses that with a 409, because the schema describes documents
    /// that are already written, and the operator will not delete and
    /// recreate the index to force the change. The conflict appears as an
    /// `IndicesReconciled=False` condition and stays there until a human
    /// resolves it. See `operator/README.md`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indices: Vec<IndexSpec>,

    /// Periodic snapshotting of all three stores plus log offsets.
    #[serde(default)]
    pub snapshot: SnapshotSpec,

    /// Automatic promotion when the node leading a shard is gone. Disabled
    /// unless you say otherwise.
    #[serde(default)]
    pub failover: FailoverSpec,

    /// Scheduling knobs applied to the generated pod template.
    #[serde(default)]
    pub scheduling: SchedulingSpec,

    /// What the *operator's own client* trusts when the pods serve HTTPS.
    ///
    /// This does not switch TLS on; `config.extraEnv` does, by giving wagond
    /// `WAGON_TLS_CERT` and `WAGON_TLS_KEY`. It says what the operator should
    /// believe about the certificate it then meets.
    #[serde(default)]
    pub tls: TlsSpec,

    /// Extra labels to put on every generated object.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

fn default_replicas() -> i32 {
    1
}
fn default_image() -> String {
    "ghcr.io/wagondb/wagond".to_string()
}
fn default_version() -> String {
    "1.0.0".to_string()
}

/// Per-replica persistent volume for the data directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageSpec {
    /// Volume size, e.g. `50Gi`. Must hold the index, the doc store, the
    /// counter store, the WAL and one snapshot being written.
    #[serde(default = "default_storage_size")]
    pub size: String,

    /// StorageClass name. `None` means the cluster default. Use a local or
    /// otherwise fast class: every read is served from this volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
}

fn default_storage_size() -> String {
    "20Gi".to_string()
}

impl Default for StorageSpec {
    fn default() -> Self {
        Self {
            size: default_storage_size(),
            class_name: None,
        }
    }
}

/// How often the writer commits, how often it snapshots, and how hard it
/// fsyncs. These map one-for-one onto wagond's CLI flags.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSpec {
    /// `--commit-interval-ms`: how long a write waits before readers can see
    /// it. Lower is fresher and more expensive.
    #[serde(default = "default_commit_interval_ms")]
    pub commit_interval_ms: u64,

    /// `--snapshot-interval-s`: how often all three stores plus log offsets are
    /// written out together. This is also your recovery-time knob — a replica
    /// restores the last snapshot and replays only what came after it.
    #[serde(default = "default_snapshot_interval_s")]
    pub snapshot_interval_s: u64,

    /// `--wal-sync`: durability of the local write-ahead log.
    #[serde(default)]
    pub wal_sync: WalSync,

    /// `--log-level`, e.g. `info` or `wagon_index=debug,info`.
    #[serde(default = "default_log_level")]
    pub log_level: String,

    /// `--log-format`.
    #[serde(default)]
    pub log_format: LogFormat,

    /// `--search-timeout-ms`: deadline applied to a search that does not set
    /// `timeout_ms` itself.
    #[serde(default = "default_search_timeout_ms")]
    pub search_timeout_ms: u64,

    /// `--shutdown-grace-ms`: keep serving this long after SIGTERM, so whatever
    /// is in front notices `/readyz` has gone red before the listener closes.
    /// This is the in-process half of the drain; the pod's `preStop` sleep is
    /// the Kubernetes half, and they stack.
    #[serde(default = "default_shutdown_grace_ms")]
    pub shutdown_grace_ms: u64,

    /// Additional raw environment variables for the container. Escape hatch for
    /// flags this CRD does not model yet; they are set *after* the generated
    /// `WAGON_*` variables, so they win.
    ///
    /// Values are literals and a StatefulSet has one pod template, so every
    /// pod gets the same string. `WAGON_NODE_ID` is refused here above one
    /// replica for that reason: identical node ids make placement and
    /// leadership meaningless. Leave it unset and wagond uses the pod name.
    ///
    /// A `KAUS_*` name, from a manifest written before the rename, is read as
    /// its `WAGON_*` one.
    #[serde(
        default,
        deserialize_with = "current_env_names",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub extra_env: BTreeMap<String, String>,
}

impl ConfigSpec {
    /// Why this config cannot be deployed to `replicas` pods, if it cannot.
    ///
    /// # Why `WAGON_NODE_ID` is the one variable that is refused
    ///
    /// A node id is not a label. It is what an index's `shard_nodes` names,
    /// what a replication push is addressed to, what a promotion records in
    /// `status.shardLeaders`, and what a node uses to recognise its own
    /// previous leadership. Two nodes answering to one id do not collide
    /// loudly — the cluster comes up, every pod claims every shard placed on
    /// that id, writes go to whichever one a peer resolved first, and the
    /// operator has no way to tell them apart to notice. There is no symptom
    /// except wrong answers.
    ///
    /// The operator can prove this statically, which is why the check is
    /// here and not in wagond: `extraEnv` holds literals, a StatefulSet has
    /// one pod template, so a value set here *is* the same value on every
    /// pod. wagond, by contrast, cannot know at startup that another process
    /// somewhere shares its id without asking peers that may not be up yet —
    /// which would make booting depend on the cluster already being up.
    ///
    /// Only refused above one replica, because below it there is nothing to
    /// duplicate and refusing a configuration that demonstrably works would
    /// be the operator overreaching. Scaling up is itself a spec edit, and
    /// this check runs before anything is applied, so the second pod is
    /// never created with a borrowed id.
    pub fn problem(&self, replicas: i32) -> Option<String> {
        if replicas > 1 {
            if let Some(id) = self.extra_env.get("WAGON_NODE_ID") {
                return Some(format!(
                    "config.extraEnv sets WAGON_NODE_ID={id:?}, and a StatefulSet gives \
                     every pod the same template — so all {replicas} pods would call \
                     themselves {id:?}. A node id is what an index's shard_nodes names \
                     and what a promotion records, so duplicating it makes placement and \
                     leadership mean nothing, silently and with no symptom but wrong \
                     answers. Remove it: wagond defaults its id to the hostname, which in \
                     a StatefulSet is the pod name — unique per pod and the same after \
                     every restart, which is exactly what the id has to be"
                ));
            }
        }
        None
    }
}

/// Every check on `extraEnv` looks for a `WAGON_*` name, so an override under
/// the old one would lose to the generated variable without anybody saying so.
fn current_env_names<'de, D>(d: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut env = BTreeMap::<String, String>::deserialize(d)?;
    let old: Vec<String> = env
        .keys()
        .filter(|k| k.starts_with("KAUS_"))
        .cloned()
        .collect();
    for name in old {
        let value = env.remove(&name).expect("just listed");
        env.entry(name.replacen("KAUS_", "WAGON_", 1))
            .or_insert(value);
    }
    Ok(env)
}

fn default_commit_interval_ms() -> u64 {
    1000
}
/// Matches wagond's own default, so a WagonCluster that says nothing about
/// snapshots behaves exactly like `wagond` run by hand.
fn default_snapshot_interval_s() -> u64 {
    300
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_search_timeout_ms() -> u64 {
    5_000
}
fn default_shutdown_grace_ms() -> u64 {
    5_000
}

impl Default for ConfigSpec {
    fn default() -> Self {
        Self {
            commit_interval_ms: default_commit_interval_ms(),
            snapshot_interval_s: default_snapshot_interval_s(),
            wal_sync: WalSync::default(),
            log_level: default_log_level(),
            log_format: LogFormat::default(),
            search_timeout_ms: default_search_timeout_ms(),
            shutdown_grace_ms: default_shutdown_grace_ms(),
            extra_env: BTreeMap::new(),
        }
    }
}

/// `--wal-sync`. Unit-only variants, so the generated schema stays structural.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WalSync {
    /// fsync every record. Slowest, loses nothing on an unclean pod kill.
    Always,
    /// fsync on a timer. Default.
    #[default]
    Interval,
    /// Never fsync explicitly. Fast; a node-level crash can lose the tail.
    Never,
}

impl WalSync {
    pub fn as_str(self) -> &'static str {
        match self {
            WalSync::Always => "always",
            WalSync::Interval => "interval",
            WalSync::Never => "never",
        }
    }
}

/// `--log-format`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Text,
    #[default]
    Json,
}

impl LogFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            LogFormat::Text => "text",
            LogFormat::Json => "json",
        }
    }
}

/// An index that should exist on this cluster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct IndexSpec {
    /// Index name, as it appears in `/v1/indices/{index}`.
    pub name: String,

    /// The schema document, as a JSON string.
    ///
    /// It is a string rather than an embedded object on purpose: Kubernetes
    /// requires structural schemas, and an open-ended object would have to be
    /// `x-kubernetes-preserve-unknown-fields`, which turns off all validation
    /// and silently drops nothing-but-also-checks-nothing. A string round-trips
    /// exactly.
    pub schema: String,
}

/// Periodic snapshots. A snapshot is what makes replica loss a non-event and
/// what bounds restart time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSpec {
    /// Whether wagond writes periodic snapshots at all.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Snapshot period in seconds. Overrides `config.snapshotIntervalS` when
    /// set, so the two spellings cannot disagree in the rendered config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u64>,

    /// How many snapshots to keep.
    ///
    /// v0.1: rendered into the config for wagond to act on. The operator does
    /// not prune snapshots itself.
    #[serde(default = "default_retain")]
    pub retain: u32,
}

fn default_true() -> bool {
    true
}
fn default_retain() -> u32 {
    3
}

impl Default for SnapshotSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: None,
            retain: default_retain(),
        }
    }
}

/// Where the replicas are allowed to land.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SchedulingSpec {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_selector: BTreeMap<String, String>,

    /// Tolerations, passed through verbatim.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tolerations: Vec<k8s_openapi::api::core::v1::Toleration>,

    /// Spread replicas across nodes with a required (hard) anti-affinity rule
    /// rather than a preferred one. Replicas are independent full copies, so
    /// this buys pure availability and costs nothing in correctness — but a
    /// hard rule leaves pods Pending when there are fewer nodes than replicas.
    #[serde(default)]
    pub require_node_anti_affinity: bool,

    /// Topology key used for both the anti-affinity rule and the spread
    /// constraint.
    #[serde(default = "default_topology_key")]
    pub topology_key: String,
}

fn default_topology_key() -> String {
    "kubernetes.io/hostname".to_string()
}

// Written out rather than derived, for the third time in this file and the
// most expensive of the three. A derived `Default` gives `topology_key` an
// empty string; `topology_key` has no `skip_serializing_if`, so that empty
// string becomes the CRD's own structural default, and the API server stamps
// `topologyKey: ""` onto every cluster that never mentions scheduling --
// which is every cluster, including the minimal example.
//
// An empty topologyKey is not a weaker rule. It is invalid: the StatefulSet
// controller refuses to create the pod at all, with "topologyKey: Required
// value: can not be empty". The StatefulSet appears, the PVC binds, and no
// pod is ever created -- while the WagonCluster sits in Progressing saying
// "replicas are restoring a snapshot and replaying the write log", which is
// a sentence about a pod that does not exist.
//
// So the operator shipped unable to start a single cluster from its own
// documented example, and said something false about why.
impl Default for SchedulingSpec {
    fn default() -> Self {
        Self {
            node_selector: BTreeMap::new(),
            tolerations: Vec::new(),
            require_node_anti_affinity: false,
            topology_key: default_topology_key(),
        }
    }
}

/// What the operator's own HTTP client trusts when it dials a wagond pod over
/// HTTPS.
///
/// # When any of this applies
///
/// Only when the pods are actually serving TLS, which they do when
/// `config.extraEnv` carries `WAGON_TLS_CERT` and `WAGON_TLS_KEY`. On a cluster
/// without those, every field here is ignored and the operator speaks plain
/// HTTP exactly as it always has. Setting these fields never turns TLS on.
///
/// # What happens if you set none of it
///
/// The operator trusts its own container's CA store (`/etc/ssl/certs`). That
/// is enough for a publicly-issued certificate, and for a cluster that
/// injects an organisation-wide trust bundle into every pod. It is **not**
/// enough for the usual case — a cert-manager Issuer private to the cluster —
/// and that shows up as `IndicesReconciled=False` quoting rustls'
/// `UnknownIssuer`. Point `caSecret` at the CA and it goes away.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TlsSpec {
    /// Mount this Secret into the wagond pods and point wagond at it, so the
    /// pods actually serve HTTPS.
    ///
    /// This is the only way to get a certificate *into* a pod through this
    /// CRD: there is no general extra-volumes field, and `config.extraEnv`
    /// can set `WAGON_TLS_CERT` to a path but cannot put a file there. A
    /// cert-manager Certificate's Secret has exactly the three keys this
    /// expects (`tls.crt`, `tls.key`, and `ca.crt` for `caSecret` above), so
    /// in the common case the same Secret is named twice and nothing else is
    /// needed.
    ///
    /// Setting this renders `WAGON_TLS_CERT` and `WAGON_TLS_KEY` into the
    /// cluster's ConfigMap, which changes the hash stamped on the pod
    /// template — so turning TLS on rolls the pods, with the operator's usual
    /// snapshot first. `config.extraEnv` still wins if it sets either
    /// variable itself, in which case the Secret is still mounted and the
    /// path is yours to get right.
    ///
    /// Rotation is the kubelet's: it refreshes the mounted files in place.
    /// Whether wagond picks a new certificate up without a restart is wagond's
    /// question, not this field's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_secret: Option<ServingCertRef>,

    /// Trust the PEM CA bundle held in this Secret, in the same namespace as
    /// the WagonCluster.
    ///
    /// This is the field `config.extraEnv` cannot replace: `extraEnv` is a
    /// `map<string,string>`, so it can hold a path but not a reference to the
    /// object that supplies the bytes. A cert-manager Certificate writes its
    /// issuing CA to `ca.crt` of the Secret it manages, which is this field's
    /// default key, so the common case is three words of YAML.
    ///
    /// The operator needs `get` on Secrets in that namespace; `deploy/rbac.yaml`
    /// grants it. A missing Secret, or a missing key, is reported and nothing
    /// falls back to trusting more than it should.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_secret: Option<CaBundleRef>,

    /// Trust the PEM CA bundle held in this ConfigMap, in the same namespace.
    ///
    /// The same thing for setups that keep the CA certificate — which is
    /// public — out of Secrets. Kubernetes' own
    /// `kube-root-ca.crt`-style bundles live in ConfigMaps, so this is the
    /// field to use with a cluster trust-bundle controller.
    ///
    /// Setting both this and `caSecret` is rejected rather than silently
    /// resolved in some order nobody can remember.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_config_map: Option<CaBundleRef>,

    /// Verify every pod's certificate against this name instead of the pod's
    /// own DNS name.
    ///
    /// By default the operator requires the certificate to cover the address
    /// it dialled — `{statefulset}-{ordinal}.{headless}.{namespace}.svc` —
    /// because a name that matches the address is the only thing proving the
    /// answer came from the pod we meant. A certificate issued for the
    /// Service name, or one shared unchanged by every replica, will not cover
    /// those, and this field is the supported way to say so.
    ///
    /// It is **not** an escape hatch: the chain must still reach a trusted
    /// CA, and the certificate must still carry this name. It only changes
    /// *which* name is required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,

    /// Accept **any** certificate from whatever answers on the pod's address:
    /// expired, self-signed, issued for a different name, or presented by
    /// something that is not wagond at all.
    ///
    /// This turns the connection into encryption without authentication. On a
    /// cluster network that means anything able to win a DNS race or occupy
    /// the address can read the index schemas the operator applies and can
    /// answer its snapshot and promotion requests. It is here because
    /// self-signed test clusters are real, and it is off unless you write it
    /// down.
    ///
    /// Before reaching for it, try `serverName`: a name mismatch is the
    /// common reason people disable verification, and `serverName` fixes that
    /// without giving up the rest.
    #[serde(default)]
    pub insecure_skip_verify: bool,
}

/// A Secret or ConfigMap in the WagonCluster's namespace holding a PEM CA
/// bundle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CaBundleRef {
    /// Object name. Same namespace as the WagonCluster; there is deliberately
    /// no cross-namespace form, because that is a privilege-escalation
    /// question dressed up as a convenience.
    pub name: String,

    /// Which key in it holds the PEM. Defaults to `ca.crt`, which is what
    /// cert-manager and Kubernetes' own CA ConfigMaps use.
    #[serde(default = "default_ca_key")]
    pub key: String,
}

fn default_ca_key() -> String {
    "ca.crt".to_string()
}

/// A Secret holding the certificate and key the wagond pods serve HTTPS with.
///
/// Mounted read-only at `/etc/wagon/tls`, with the whole Secret present —
/// which is deliberate, because a cert-manager Secret also carries `ca.crt`
/// and a sidecar or an init container may want it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServingCertRef {
    /// Secret name, in the WagonCluster's namespace.
    pub name: String,

    /// Key holding the PEM certificate chain. Defaults to `tls.crt`, the
    /// `kubernetes.io/tls` convention.
    #[serde(default = "default_cert_key")]
    pub cert_key: String,

    /// Key holding the PEM private key. Defaults to `tls.key`.
    #[serde(default = "default_key_key")]
    pub key_key: String,
}

fn default_cert_key() -> String {
    "tls.crt".to_string()
}
fn default_key_key() -> String {
    "tls.key".to_string()
}

impl TlsSpec {
    /// The one combination that cannot be honoured, as a sentence.
    ///
    /// Returned rather than resolved: picking one of the two CAs silently
    /// means the cluster trusts something other than what its YAML says, and
    /// nobody finds out until the wrong one expires.
    pub fn problem(&self) -> Option<String> {
        if self.ca_secret.is_some() && self.ca_config_map.is_some() {
            return Some(
                "spec.tls sets both caSecret and caConfigMap; name exactly one place for \
                 the CA bundle"
                    .to_string(),
            );
        }
        None
    }
}

/// Observed state. Written to the `status` subresource only.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WagonClusterStatus {
    /// Replicas the StatefulSet reports as existing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,

    /// Replicas passing `/readyz`. A replica that is restoring a snapshot and
    /// replaying the log is alive but deliberately not ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_replicas: Option<i32>,

    /// One of `Pending`, `Progressing`, `Ready`, `Degraded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,

    /// Standard-shaped conditions: `Available`, `Progressing`,
    /// `ReplicationConfigured`, `IndicesReconciled`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<WagonCondition>,

    /// `metadata.generation` of the spec this status describes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,

    /// Last snapshot the operator knows about, RFC3339.
    ///
    /// Read the name literally. wagond takes its own periodic snapshots on
    /// `config.snapshotIntervalS` and tells nobody; there is no endpoint that
    /// reports the newest one. The only snapshots the operator hears about
    /// are the ones it asks for itself, which it does immediately before a
    /// change that will roll the pods, so that each restarting replica has
    /// less log to replay.
    ///
    /// So a healthy cluster snapshotting every five minutes can show a
    /// `lastSnapshot` from whenever it was last upgraded. This is not a
    /// freshness alarm and alerting on its age will page you about nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot: Option<String>,

    /// Every shard whose leader the operator has moved, and where it moved
    /// it to. One entry per shard, replaced in place rather than appended to:
    /// this is a table of who leads what, not a history, so it is bounded by
    /// the number of shards and not by how long the cluster has been up.
    ///
    /// It is also the operator's memory. Nothing else tells a later pass that
    /// the node named first in the declared placement is no longer the one
    /// taking writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shard_leaders: Vec<ShardLeadership>,
}

/// One shard's leadership, as the operator last changed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShardLeadership {
    /// The index the shard belongs to.
    pub index: String,
    /// Its position in `shard_nodes`, counting from zero.
    pub shard: u32,
    /// The node that led it before, and that was gone when we moved it.
    pub from: String,
    /// The node leading it now.
    pub to: String,
    /// When the operator promoted it, RFC3339.
    pub at: String,
    /// The leadership epoch wagond reported for the promotion. Absent when
    /// wagond answered without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
}

/// A status condition, shaped like `metav1.Condition`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WagonCondition {
    /// e.g. `Available`.
    #[serde(rename = "type")]
    pub type_: String,
    /// `True`, `False` or `Unknown`.
    pub status: String,
    /// CamelCase machine-readable reason.
    pub reason: String,
    /// Human-readable detail.
    pub message: String,
    /// RFC3339 timestamp of the last status flip.
    pub last_transition_time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

/// Rewrite unsigned integer formats into ones Kubernetes recognises.
///
/// `schemars` describes a `u64` as `format: uint64` and a `u32` as
/// `format: uint32`, which are correct JSON Schema and meaningless to the
/// Kubernetes API server: its OpenAPI dialect knows `int32` and `int64` and
/// nothing else for integers. Applying a CRD that carries them prints
///
/// ```text
/// Warning: unrecognized format "uint64"
/// Warning: unrecognized format "uint32"
/// ```
///
/// once per distinct format. The object is still created and everything
/// works, which is exactly why this lasted: the only damage is that the
/// first thing a stranger sees when installing Wagon is two warnings, and
/// anyone running `kubectl --warnings-as-errors`, or a GitOps controller
/// that treats warnings as failures, is blocked outright.
///
/// `minimum: 0` is kept alongside, because dropping the `u` from the format
/// would otherwise widen every one of these fields to accept negatives, and
/// a `retain: -1` the API server waves through is a worse bug than the
/// warning being fixed. In practice `schemars` already emits that `minimum`
/// for unsigned types -- regenerating the CRD after this change moves nine
/// lines and adds none -- so the insert below is a guard against a future
/// `schemars` that stops doing so, not a correction of one that does.
///
/// This walks the finished schema rather than annotating each field, so a
/// `u32` added to the CRD next year is covered without anyone remembering
/// this function exists.
fn kubernetes_integer_formats(node: &mut serde_json::Value) {
    match node {
        serde_json::Value::Object(map) => {
            let rewritten = match map.get("format").and_then(serde_json::Value::as_str) {
                Some("uint64") | Some("uint") | Some("usize") => Some("int64"),
                Some("uint32") | Some("uint16") | Some("uint8") => Some("int32"),
                _ => None,
            };
            if let Some(k8s) = rewritten {
                map.insert("format".to_string(), serde_json::Value::from(k8s));
                map.entry("minimum")
                    .or_insert_with(|| serde_json::Value::from(0));
            }
            for value in map.values_mut() {
                kubernetes_integer_formats(value);
            }
        }
        serde_json::Value::Array(items) => {
            for value in items {
                kubernetes_integer_formats(value);
            }
        }
        _ => {}
    }
}

/// The `WagonCluster` CRD, as Kubernetes should receive it.
///
/// Everything that needs the CRD goes through here rather than calling
/// `WagonCluster::crd()` directly, so the format rewrite above cannot be
/// skipped by a new caller.
pub fn wagon_cluster_crd() -> anyhow::Result<CustomResourceDefinition> {
    use kube::CustomResourceExt;
    let mut doc = serde_json::to_value(WagonCluster::crd())
        .map_err(|e| anyhow::anyhow!("converting the WagonCluster CRD to JSON: {e}"))?;
    kubernetes_integer_formats(&mut doc);
    serde_json::from_value(doc)
        .map_err(|e| anyhow::anyhow!("rebuilding the WagonCluster CRD after the format fix: {e}"))
}

/// Render the CRD as a YAML document, for `--emit-crd`.
pub fn crd_yaml() -> anyhow::Result<String> {
    let crd = wagon_cluster_crd()?;
    let body = serde_saphyr::to_string(&crd)
        .map_err(|e| anyhow::anyhow!("serialising WagonCluster CRD to YAML: {e}"))?;
    Ok(format!(
        "# Generated by `wagon-operator --emit-crd`. Do not edit by hand.\n---\n{body}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_under_the_old_name_is_the_override() {
        let cfg: ConfigSpec = serde_json::from_value(serde_json::json!({
            "extraEnv": {
                "KAUS_NODE_ID": "a",
                "KAUS_ADDR": "old",
                "WAGON_ADDR": "new",
                "RUST_LOG": "info"
            }
        }))
        .expect("parses");
        let got: Vec<(&str, &str)> = cfg
            .extra_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("RUST_LOG", "info"),
                ("WAGON_ADDR", "new"),
                ("WAGON_NODE_ID", "a")
            ]
        );
        assert!(cfg.problem(2).is_some(), "a shared node id is refused");
    }
    use kube::CustomResourceExt;

    /// Issue #48: the API server warns once per unrecognised format, so a
    /// first install printed two warnings before it printed anything else.
    #[test]
    fn the_crd_carries_no_format_kubernetes_cannot_read() {
        let yaml = crd_yaml().expect("emitting the CRD");
        assert!(
            !yaml.contains("format: uint"),
            "the CRD still has an unsigned format; Kubernetes knows int32 and int64 only"
        );
        // Not vacuous: the fields that had them are still integers with a
        // format, rather than having lost it altogether.
        assert!(
            yaml.contains("format: int64"),
            "no int64 survived the rewrite"
        );
        assert!(
            yaml.contains("format: int32"),
            "no int32 survived the rewrite"
        );
    }

    /// Dropping the `u` must not let a negative through.
    ///
    /// Checked against the fields the rewrite actually changes, found by
    /// diffing the raw schema with the fixed one. An earlier version of this
    /// test demanded a minimum on every formatted integer and failed on
    /// `tolerationSeconds` (a Kubernetes core type) and `status.readyReplicas`
    /// -- both genuinely signed, neither touched here. Asking for a floor on
    /// a field that may legitimately go negative is not the invariant.
    #[test]
    fn every_field_the_rewrite_touches_keeps_its_floor() {
        use kube::CustomResourceExt;

        fn unsigned_paths(node: &serde_json::Value, path: &str, out: &mut Vec<String>) {
            match node {
                serde_json::Value::Object(map) => {
                    if map
                        .get("format")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|f| f.starts_with("uint"))
                    {
                        out.push(path.to_string());
                    }
                    for (k, v) in map {
                        unsigned_paths(v, &format!("{path}.{k}"), out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for (i, v) in items.iter().enumerate() {
                        unsigned_paths(v, &format!("{path}[{i}]"), out);
                    }
                }
                _ => {}
            }
        }

        fn at<'a>(doc: &'a serde_json::Value, path: &str) -> &'a serde_json::Value {
            let mut node = doc;
            for part in path.split('.').filter(|p| !p.is_empty()) {
                node = match part.split_once('[') {
                    Some((name, idx)) => {
                        let i: usize = idx.trim_end_matches(']').parse().expect("index");
                        &node[name][i]
                    }
                    None => &node[part],
                };
            }
            node
        }

        let raw = serde_json::to_value(WagonCluster::crd()).expect("raw CRD to JSON");
        let mut unsigned = Vec::new();
        unsigned_paths(&raw, "", &mut unsigned);
        assert!(
            !unsigned.is_empty(),
            "no unsigned formats in the raw schema -- this test would pass vacuously"
        );

        let fixed = serde_json::to_value(wagon_cluster_crd().expect("fixed CRD"))
            .expect("fixed CRD to JSON");
        for path in &unsigned {
            let node = at(&fixed, path);
            let format = node["format"].as_str().unwrap_or("<missing>");
            assert!(
                format == "int64" || format == "int32",
                "{path} is still {format}"
            );
            assert!(
                node.get("minimum").is_some(),
                "{path} became {format} and lost its floor, so it now accepts negatives"
            );
        }
        println!(
            "{} unsigned fields rewritten, all still floored",
            unsigned.len()
        );
    }

    /// The rewrite runs over the whole document, so a field added later is
    /// covered without anyone remembering it exists.
    #[test]
    fn the_rewrite_reaches_a_nested_unsigned_format() {
        let mut doc = serde_json::json!({
            "spec": {"deep": {"nested": [{"type": "integer", "format": "uint64"}]}},
            "untouched": {"type": "string", "format": "date-time"}
        });
        kubernetes_integer_formats(&mut doc);
        assert_eq!(doc["spec"]["deep"]["nested"][0]["format"], "int64");
        assert_eq!(doc["spec"]["deep"]["nested"][0]["minimum"], 0);
        assert_eq!(
            doc["untouched"]["format"], "date-time",
            "a string format was altered"
        );
    }

    #[test]
    fn an_existing_minimum_is_left_alone() {
        let mut doc = serde_json::json!({"type": "integer", "format": "uint32", "minimum": 1});
        kubernetes_integer_formats(&mut doc);
        assert_eq!(doc["format"], "int32");
        assert_eq!(
            doc["minimum"], 1,
            "a floor the schema already set was overwritten"
        );
    }

    #[test]
    fn crd_has_the_expected_identity() {
        let crd = WagonCluster::crd();
        assert_eq!(crd.spec.group, "wagon.sh");
        assert_eq!(crd.spec.names.kind, "WagonCluster");
        assert_eq!(crd.spec.names.plural, "wagonclusters");
        assert_eq!(crd.spec.versions.len(), 1);
        assert_eq!(crd.spec.versions[0].name, "v1alpha1");
        assert!(crd.spec.versions[0].subresources.is_some());
    }

    #[test]
    fn defaults_round_trip() {
        let spec: WagonClusterSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(spec.replicas, 1);
        assert_eq!(spec.config.commit_interval_ms, 1000);
        assert_eq!(spec.config.wal_sync, WalSync::Interval);
        assert_eq!(spec.storage.size, "20Gi");
        assert!(spec.snapshot.enabled);
    }

    /// Automatic leadership change is the one thing in this operator that
    /// must never start happening because somebody upgraded it.
    #[test]
    fn failover_is_off_unless_asked_for() {
        let spec: WagonClusterSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!spec.failover.enabled);
        assert_eq!(spec.failover.grace_period_seconds, 120);

        // And a cluster that turns it on without saying more still gets the
        // full grace period rather than zero.
        let asked: WagonClusterSpec =
            serde_json::from_value(serde_json::json!({"failover": {"enabled": true}})).unwrap();
        assert!(asked.failover.enabled);
        assert_eq!(asked.failover.grace_period_seconds, 120);
    }

    /// The structural schema has to carry the same default, because that is
    /// the one the API server applies to a spec that never mentions the
    /// field. A `false` here and a `true` in Rust would mean the operator
    /// and `kubectl get -o yaml` disagree about whether failover is on.
    #[test]
    fn the_generated_schema_defaults_failover_to_off() {
        let yaml = crd_yaml().unwrap();
        let start = yaml.find("failover:").expect("a failover property");
        let window = &yaml[start..start + 600.min(yaml.len() - start)];
        assert!(window.contains("gracePeriodSeconds"), "{window}");
        assert!(
            window.contains("default: false") || window.contains("default: 'false'"),
            "the CRD must default enabled to false: {window}"
        );
    }

    #[test]
    fn crd_yaml_renders() {
        let yaml = crd_yaml().unwrap();
        assert!(yaml.contains("wagonclusters.wagon.sh"));
    }

    /// Verification is on unless somebody writes down that it should not be.
    /// A `true` default here is the whole feature undone.
    #[test]
    fn certificate_verification_is_on_by_default() {
        let spec: WagonClusterSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!spec.tls.insecure_skip_verify);
        assert!(spec.tls.ca_secret.is_none());
        assert!(spec.tls.ca_config_map.is_none());
        assert!(spec.tls.server_name.is_none());
        assert!(spec.tls.problem().is_none());

        // And the structural schema the API server applies agrees, at both
        // layers: the default for a spec with no `tls` block at all, and the
        // default for a `tls` block that sets only the other fields.
        let yaml = crd_yaml().unwrap();
        assert!(
            yaml.contains("insecureSkipVerify: false"),
            "the `tls` object's own default must have verification on"
        );
        let property = yaml
            .rfind("insecureSkipVerify:")
            .expect("the opt-out property");
        let window = &yaml[property..(property + 120).min(yaml.len())];
        assert!(window.contains("default: false"), "{window}");
    }

    /// `ca.crt` is what cert-manager writes and what Kubernetes' own CA
    /// ConfigMaps use, so naming only the object is the common case.
    #[test]
    fn a_ca_reference_defaults_to_the_conventional_key() {
        let spec: WagonClusterSpec =
            serde_json::from_value(serde_json::json!({"tls": {"caSecret": {"name": "wagond-ca"}}}))
                .unwrap();
        let reference = spec.tls.ca_secret.unwrap();
        assert_eq!(reference.name, "wagond-ca");
        assert_eq!(reference.key, "ca.crt");
    }

    /// Two CAs is the one combination that has no right answer, so it is
    /// refused rather than resolved in whichever order the code happens to
    /// check them.
    #[test]
    fn naming_two_places_for_the_ca_is_a_problem_not_a_preference() {
        let spec: WagonClusterSpec = serde_json::from_value(serde_json::json!({"tls": {
            "caSecret": {"name": "a"},
            "caConfigMap": {"name": "b"},
        }}))
        .unwrap();
        let problem = spec.tls.problem().expect("both CAs must be refused");
        assert!(problem.contains("caSecret") && problem.contains("caConfigMap"));
    }

    /// The shipped examples must actually deserialise into the types the
    /// operator reconciles — otherwise `kubectl apply` succeeds (the CRD schema
    /// is looser than serde) and the operator then chokes on every pass.
    #[test]
    /// Each example parses *and* brings the namespace it puts itself in.
    ///
    /// This used to read the whole file as a single `WagonCluster`, which is
    /// why #49 survived: an example that created its own namespace could not
    /// have passed, so the only shape the test allowed was the broken one.
    /// Now it reads the documents in order and checks what actually matters,
    /// which is whether `kubectl apply -f` on an empty cluster would work.
    fn shipped_examples_parse_and_bring_their_namespace() {
        for file in [
            "wagoncluster-minimal.yaml",
            "wagoncluster-indices.yaml",
            "wagoncluster-tls.yaml",
        ] {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/");
            let text = std::fs::read_to_string(format!("{path}{file}")).unwrap();

            // Split on a line that is exactly `---`, so a `---` inside a
            // comment or a string cannot cut a document in half.
            let mut docs: Vec<String> = Vec::new();
            let mut current = String::new();
            for line in text.lines() {
                if line.trim() == "---" {
                    docs.push(std::mem::take(&mut current));
                } else {
                    current.push_str(line);
                    current.push('\n');
                }
            }
            docs.push(current);
            let docs: Vec<String> = docs
                .into_iter()
                .filter(|d| {
                    d.lines()
                        .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                })
                .collect();

            assert_eq!(
                docs.len(),
                2,
                "examples/{file}: expected a Namespace then a WagonCluster, found {} documents",
                docs.len()
            );
            assert!(
                docs[0].contains("kind: Namespace") && docs[0].contains("name: search"),
                "examples/{file}: the first document must create the `search` namespace, \
                 or applying this to an empty cluster fails with `namespaces \"search\" not found`"
            );

            let cluster = docs
                .iter()
                .find(|d| d.contains("kind: WagonCluster"))
                .unwrap_or_else(|| panic!("examples/{file} has no WagonCluster"));
            let parsed: WagonCluster = serde_saphyr::from_str(cluster)
                .unwrap_or_else(|e| panic!("examples/{file} does not parse: {e}"));
            assert!(parsed.spec.replicas >= 1, "examples/{file}");
        }
    }
}
