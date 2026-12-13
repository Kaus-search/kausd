//! The `KausCluster` custom resource.
//!
//! # What a KausCluster is
//!
//! A Kaus cluster is *n* full copies of the same data. There is no sharding,
//! no consensus protocol and no rebalancing: every replica replays the same
//! ordered write log and holds everything. So this CRD has no notion of
//! shards, shard counts or primaries, and `spec.replicas` is simply how many
//! copies you want.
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
//! built. `operator/README.md` has the detail.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::ResourceRequirements;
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
    "kaus".to_string()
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

/// Desired state of a Kaus deployment.
// clippy sees the repeated `type_ = ...` inside separate `printcolumn(...)`
// groups as one attribute written twice. They are distinct columns.
#[allow(clippy::duplicated_attributes)]
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "kaus.sh",
    version = "v1alpha1",
    kind = "KausCluster",
    plural = "kausclusters",
    singular = "kauscluster",
    shortname = "kaus",
    namespaced,
    status = "KausClusterStatus",
    derive = "PartialEq",
    doc = "A Kaus search deployment: N interchangeable full copies of one dataset.",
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
pub struct KausClusterSpec {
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

    /// Image tag, i.e. the kausd version to run.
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

    /// kausd runtime configuration. Rendered into a ConfigMap and consumed as
    /// `KAUS_*` environment variables.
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
    /// kausd refuses that with a 409, because the schema describes documents
    /// that are already written, and the operator will not delete and
    /// recreate the index to force the change. The conflict appears as an
    /// `IndicesReconciled=False` condition and stays there until a human
    /// resolves it. See `operator/README.md`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indices: Vec<IndexSpec>,

    /// Periodic snapshotting of all three stores plus log offsets.
    #[serde(default)]
    pub snapshot: SnapshotSpec,

    /// Scheduling knobs applied to the generated pod template.
    #[serde(default)]
    pub scheduling: SchedulingSpec,

    /// Extra labels to put on every generated object.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

fn default_replicas() -> i32 {
    1
}
fn default_image() -> String {
    "ghcr.io/kaus-search/kausd".to_string()
}
fn default_version() -> String {
    "0.1.0".to_string()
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
/// fsyncs. These map one-for-one onto kausd's CLI flags.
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

    /// `--log-level`, e.g. `info` or `kaus_index=debug,info`.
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
    /// `KAUS_*` variables, so they win.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_env: BTreeMap<String, String>,
}

fn default_commit_interval_ms() -> u64 {
    1000
}
/// Matches kausd's own default, so a KausCluster that says nothing about
/// snapshots behaves exactly like `kausd` run by hand.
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
    /// Whether kausd writes periodic snapshots at all.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Snapshot period in seconds. Overrides `config.snapshotIntervalS` when
    /// set, so the two spellings cannot disagree in the rendered config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u64>,

    /// How many snapshots to keep.
    ///
    /// v0.1: rendered into the config for kausd to act on. The operator does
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
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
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

/// Observed state. Written to the `status` subresource only.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KausClusterStatus {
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
    pub conditions: Vec<KausCondition>,

    /// `metadata.generation` of the spec this status describes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,

    /// Last snapshot the operator knows about, RFC3339.
    ///
    /// Read the name literally. kausd takes its own periodic snapshots on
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
}

/// A status condition, shaped like `metav1.Condition`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KausCondition {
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

/// Render the CRD as a YAML document, for `--emit-crd`.
pub fn crd_yaml() -> anyhow::Result<String> {
    use kube::CustomResourceExt;
    let crd = KausCluster::crd();
    let body = serde_saphyr::to_string(&crd)
        .map_err(|e| anyhow::anyhow!("serialising KausCluster CRD to YAML: {e}"))?;
    Ok(format!(
        "# Generated by `kaus-operator --emit-crd`. Do not edit by hand.\n---\n{body}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::CustomResourceExt;

    #[test]
    fn crd_has_the_expected_identity() {
        let crd = KausCluster::crd();
        assert_eq!(crd.spec.group, "kaus.sh");
        assert_eq!(crd.spec.names.kind, "KausCluster");
        assert_eq!(crd.spec.names.plural, "kausclusters");
        assert_eq!(crd.spec.versions.len(), 1);
        assert_eq!(crd.spec.versions[0].name, "v1alpha1");
        assert!(crd.spec.versions[0].subresources.is_some());
    }

    #[test]
    fn defaults_round_trip() {
        let spec: KausClusterSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(spec.replicas, 1);
        assert_eq!(spec.config.commit_interval_ms, 1000);
        assert_eq!(spec.config.wal_sync, WalSync::Interval);
        assert_eq!(spec.storage.size, "20Gi");
        assert!(spec.snapshot.enabled);
    }

    #[test]
    fn crd_yaml_renders() {
        let yaml = crd_yaml().unwrap();
        assert!(yaml.contains("kausclusters.kaus.sh"));
    }

    /// The shipped examples must actually deserialise into the types the
    /// operator reconciles — otherwise `kubectl apply` succeeds (the CRD schema
    /// is looser than serde) and the operator then chokes on every pass.
    #[test]
    fn shipped_examples_parse() {
        for file in ["kauscluster-minimal.yaml", "kauscluster-indices.yaml"] {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/");
            let text = std::fs::read_to_string(format!("{path}{file}")).unwrap();
            let parsed: KausCluster = serde_saphyr::from_str(&text)
                .unwrap_or_else(|e| panic!("examples/{file} does not parse: {e}"));
            assert!(parsed.spec.replicas >= 1, "examples/{file}");
        }
    }
}
