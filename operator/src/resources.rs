//! Builders that turn a `WagonCluster` spec into the Kubernetes objects the
//! operator owns: a ConfigMap, two Services and a StatefulSet.
//!
//! Everything built here is deterministic — the same spec always renders the
//! same object — because the reconcile loop applies these with server-side
//! apply on every pass. A non-deterministic field (a timestamp, a random
//! suffix) would make every reconcile look like a change and roll the pods
//! forever.

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::{StatefulSet, StatefulSetSpec, StatefulSetUpdateStrategy};
use k8s_openapi::api::core::v1::{
    Affinity, ConfigMap, ConfigMapVolumeSource, Container, ContainerPort, EnvVar, HTTPGetAction,
    KeyToPath, Lifecycle, LifecycleHandler, PersistentVolumeClaim, PersistentVolumeClaimSpec,
    PodAffinityTerm, PodAntiAffinity, PodSecurityContext, PodSpec, PodTemplateSpec, Probe,
    SeccompProfile, SecretVolumeSource, SecurityContext, Service, ServicePort, ServiceSpec,
    SleepAction, TopologySpreadConstraint, Volume, VolumeMount, VolumeResourceRequirements,
    WeightedPodAffinityTerm,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta, OwnerReference};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::{Resource, ResourceExt};

use crate::crd::WagonCluster;

/// Field manager used for every server-side apply the operator performs.
pub const FIELD_MANAGER: &str = "wagon-operator";

/// Mount point for the data directory. Matches the image's `WAGON_DATA_DIR`
/// default and the `VOLUME` declared in the Dockerfile.
pub const DATA_DIR: &str = "/var/lib/wagon";

/// Where the rendered ConfigMap lands.
pub const CONFIG_DIR: &str = "/etc/wagon";

/// Where `spec.tls.certSecret` is mounted, when there is one.
///
/// A sibling of [`CONFIG_DIR`] and deliberately not a subdirectory of it:
/// nesting one volume inside another works, until the order the kubelet
/// mounts them in stops being the order you assumed, and then it is an
/// empty directory and a wagond that will not start.
pub const TLS_DIR: &str = "/etc/wagon-tls";

/// Volume (and volume-mount) name for that Secret.
const TLS_VOLUME: &str = "tls";

/// The one port wagond listens on: HTTP API, `/healthz`, `/readyz`, `/metrics`.
pub const HTTP_PORT: i32 = 8080;

/// Long enough for the writer to finish an in-flight commit and write a final
/// snapshot before SIGKILL. Shorter than this and a replica that was mid-commit
/// has to replay more of the log on the way back up — it never loses data, it
/// just takes longer to become ready.
pub const TERMINATION_GRACE_SECONDS: i64 = 120;

/// Give wagond this long to finish restoring a snapshot and replaying the WAL
/// before Kubernetes gives up on it: 60 x 10s.
pub const STARTUP_FAILURE_THRESHOLD: i32 = 60;

pub fn name(cluster: &WagonCluster) -> String {
    cluster.name_any()
}

pub fn headless_service_name(cluster: &WagonCluster) -> String {
    format!("{}-headless", name(cluster))
}

pub fn config_map_name(cluster: &WagonCluster) -> String {
    format!("{}-config", name(cluster))
}

/// Labels on every generated object. `app.kubernetes.io/*` is the standard set;
/// the selector below uses only the stable subset.
pub fn labels(cluster: &WagonCluster) -> BTreeMap<String, String> {
    let mut l = BTreeMap::new();
    l.insert("app.kubernetes.io/name".into(), "wagon".into());
    l.insert("app.kubernetes.io/instance".into(), name(cluster));
    l.insert("app.kubernetes.io/component".into(), "search".into());
    l.insert(
        "app.kubernetes.io/managed-by".into(),
        "wagon-operator".into(),
    );
    l.insert(
        "app.kubernetes.io/version".into(),
        cluster.spec.version.clone(),
    );
    for (k, v) in &cluster.spec.labels {
        l.insert(k.clone(), v.clone());
    }
    l
}

/// Labels used in selectors. Must never include anything that changes on an
/// upgrade — a StatefulSet's `.spec.selector` is immutable, so putting the
/// version in here would make every version bump need a delete-and-recreate.
pub fn selector_labels(cluster: &WagonCluster) -> BTreeMap<String, String> {
    let mut l = BTreeMap::new();
    l.insert("app.kubernetes.io/name".into(), "wagon".into());
    l.insert("app.kubernetes.io/instance".into(), name(cluster));
    l
}

fn owner_reference(cluster: &WagonCluster) -> Vec<OwnerReference> {
    // `controller_owner_ref` returns None only when the object has no uid,
    // which cannot happen for an object read back from the API server.
    cluster
        .controller_owner_ref(&())
        .map(|r| vec![r])
        .unwrap_or_default()
}

fn meta(cluster: &WagonCluster, object_name: String) -> ObjectMeta {
    ObjectMeta {
        name: Some(object_name),
        namespace: cluster.namespace(),
        labels: Some(labels(cluster)),
        owner_references: Some(owner_reference(cluster)),
        ..Default::default()
    }
}

/// `WAGON_*` environment for the container, derived from the spec.
///
/// These are set as explicit `env` entries rather than `envFrom` a ConfigMap on
/// purpose: a change to an `env` value changes the pod template and therefore
/// triggers a rolling update, whereas a ConfigMap edit behind `envFrom` would
/// silently do nothing until something else restarted the pods.
pub fn env(cluster: &WagonCluster) -> Vec<EnvVar> {
    let cfg = &cluster.spec.config;
    let snapshot_interval = if cluster.spec.snapshot.enabled {
        cluster
            .spec
            .snapshot
            .interval_seconds
            .unwrap_or(cfg.snapshot_interval_s)
    } else {
        // wagond reads 0 as "no periodic snapshots"; it still takes one on a
        // clean shutdown. There is no separate on/off flag, so this is how
        // `snapshot.enabled: false` is expressed.
        0
    };

    let mut vars = vec![
        ev("WAGON_DATA_DIR", DATA_DIR),
        ev("WAGON_ADDR", &format!("0.0.0.0:{HTTP_PORT}")),
        ev(
            "WAGON_COMMIT_INTERVAL_MS",
            &cfg.commit_interval_ms.to_string(),
        ),
        ev("WAGON_SNAPSHOT_INTERVAL_S", &snapshot_interval.to_string()),
        ev("WAGON_WAL_SYNC", cfg.wal_sync.as_str()),
        ev("WAGON_LOG_FORMAT", cfg.log_format.as_str()),
        ev("WAGON_LOG_LEVEL", &cfg.log_level),
        ev(
            "WAGON_SEARCH_TIMEOUT_MS",
            &cfg.search_timeout_ms.to_string(),
        ),
        ev(
            "WAGON_SHUTDOWN_GRACE_MS",
            &cfg.shutdown_grace_ms.to_string(),
        ),
    ];
    let repl = &cluster.spec.replication;
    if repl.enabled {
        vars.push(ev("WAGON_KAFKA_BROKERS", &repl.brokers.join(",")));
        vars.push(ev("WAGON_KAFKA_TOPIC_PREFIX", &repl.topic_prefix));
    }

    // Where the other nodes are. An index whose `shard_nodes` names a node
    // this one has no address for is refused *when the index opens* -- so
    // without this, a placed index cannot be created at all, and shard
    // failover has nothing to fail over.
    //
    // Only set when there is more than one pod. A single-replica cluster's
    // peer list is a list of itself, which teaches the engine nothing, and
    // omitting it means upgrading the operator does not change the pod
    // template of every existing single-node deployment.
    //
    // A `WAGON_PEERS` in `config.extraEnv` replaces this rather than being
    // appended after it. Two entries with one name in a container's `env`
    // is a thing Kubernetes permits and nothing defines; whoever wrote the
    // override should get their value, not a coin toss.
    if cluster.spec.replicas > 1 && !cfg.extra_env.contains_key("WAGON_PEERS") {
        vars.push(ev("WAGON_PEERS", &peers(cluster)));
    }

    // Serving TLS. The Secret is mounted at `TLS_DIR` by `stateful_set`;
    // these two variables are what tell wagond to use it, and they are what
    // `serves_tls` and the probe scheme key off.
    //
    // Skipped per variable when `config.extraEnv` sets it, for the same
    // reason `WAGON_PEERS` is: two entries with one name in a container's
    // `env` is something Kubernetes permits and nothing defines, and the
    // person who wrote the override should get their value. The Secret is
    // still mounted either way, so an override that points somewhere inside
    // `TLS_DIR` is a supported thing to do.
    if let Some(cert) = &cluster.spec.tls.cert_secret {
        if !cfg.extra_env.contains_key("WAGON_TLS_CERT") {
            vars.push(ev(
                "WAGON_TLS_CERT",
                &format!("{TLS_DIR}/{}", cert.cert_key),
            ));
        }
        if !cfg.extra_env.contains_key("WAGON_TLS_KEY") {
            vars.push(ev("WAGON_TLS_KEY", &format!("{TLS_DIR}/{}", cert.key_key)));
        }
    }

    for (k, v) in &cfg.extra_env {
        vars.push(ev(k, v));
    }
    vars
}

/// Every pod of this cluster as `id=url`, in ordinal order.
///
/// # Why this node is in its own peer list
///
/// A StatefulSet has one pod template, so every pod gets the same value and
/// no pod can be given a list with itself left out. That is fine: the engine
/// requires only that every *other* node an index names has an address
/// (`open_shards` checks `node != node_id && !peers.contains_key(node)`), and
/// it never looks itself up -- a shard it holds is read locally, and a
/// shard's own primary is skipped when shipping writes to the copies.
///
/// # The id
///
/// wagond's `--node-id` defaults to the hostname, which in a StatefulSet is
/// the pod name, and the operator does not override it. So the id here is
/// the pod name, and the names in an index's `shard_nodes` are pod names
/// too. One convention, nothing to keep in step.
///
/// # The scheme
///
/// `https` when the pods are serving TLS, `http` otherwise. A peer address
/// with the wrong scheme fails every replication push with a protocol error
/// rather than a connection one, which is the kind of thing that gets
/// diagnosed as a network policy for a day.
pub fn peers(cluster: &WagonCluster) -> String {
    let sts = name(cluster);
    let headless = headless_service_name(cluster);
    let namespace = cluster.namespace().unwrap_or_default();
    let scheme = if serves_tls(cluster) { "https" } else { "http" };
    (0..cluster.spec.replicas.max(0))
        .map(|ordinal| {
            format!(
                "{sts}-{ordinal}={scheme}://{sts}-{ordinal}.{headless}.{namespace}.svc:{HTTP_PORT}"
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Are the pods serving HTTPS?
///
/// wagond serves TLS when it is given `--tls-cert` and `--tls-key`, and the
/// only way to give it those through this CRD is `config.extraEnv`. So this
/// reads the one place the answer can be.
///
/// Three things read this: the peer addresses, the probe scheme, and the
/// operator's own client (`controller::tls_for`). All three are addresses
/// someone dials, and all three are wrong in the same way if they disagree
/// with what the port is actually serving — which is why they are all
/// derived from this one answer rather than from three separate fields that
/// can be set inconsistently.
///
/// Note what it reads, and what it does not. It reads `config.extraEnv`,
/// which is what actually configures wagond. It deliberately does **not**
/// read `spec.tls`: that field says what the *operator* should trust when
/// the pods serve HTTPS, and a cluster that names a CA but never gives wagond
/// a certificate is still a plain-HTTP cluster. Letting `spec.tls` flip this
/// would make the probes and the peer URLs say `https` to a port serving
/// cleartext.
pub(crate) fn serves_tls(cluster: &WagonCluster) -> bool {
    let env = &cluster.spec.config.extra_env;
    cluster.spec.tls.cert_secret.is_some()
        || env.contains_key("WAGON_TLS_CERT")
        || env.contains_key("WAGON_TLS_KEY")
}

/// What the wagond container mounts.
///
/// A function rather than a literal because `spec.tls.certSecret` adds a
/// fourth entry; the three below are unconditional and unchanged.
fn volume_mounts(cluster: &WagonCluster) -> Vec<VolumeMount> {
    let mut mounts = vec![
        VolumeMount {
            name: "data".to_string(),
            mount_path: DATA_DIR.to_string(),
            ..Default::default()
        },
        VolumeMount {
            name: "config".to_string(),
            mount_path: CONFIG_DIR.to_string(),
            read_only: Some(true),
            ..Default::default()
        },
        // The root filesystem is read-only, so anything that wants a scratch
        // file needs somewhere to put it.
        VolumeMount {
            name: "tmp".to_string(),
            mount_path: "/tmp".to_string(),
            ..Default::default()
        },
    ];
    if cluster.spec.tls.cert_secret.is_some() {
        mounts.push(VolumeMount {
            name: TLS_VOLUME.to_string(),
            mount_path: TLS_DIR.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
    }
    mounts
}

fn volumes(cluster: &WagonCluster) -> Vec<Volume> {
    let mut volumes = vec![
        Volume {
            name: "config".to_string(),
            config_map: Some(ConfigMapVolumeSource {
                name: config_map_name(cluster),
                items: Some(config_map_items(cluster)),
                ..Default::default()
            }),
            ..Default::default()
        },
        Volume {
            name: "tmp".to_string(),
            empty_dir: Some(Default::default()),
            ..Default::default()
        },
    ];
    if let Some(cert) = &cluster.spec.tls.cert_secret {
        volumes.push(Volume {
            name: TLS_VOLUME.to_string(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(cert.name.clone()),
                // 0400. The pod runs as 65532 with fsGroup 65532, so the
                // file is readable by wagond and by nothing else. A private
                // key at the default 0644 is the kind of thing a cluster
                // scanner flags and is right to.
                default_mode: Some(0o400),
                // The whole Secret, not just the two keys: a cert-manager
                // Secret also carries `ca.crt`, and mounting only what we
                // name here would quietly drop it.
                items: None,
                // The pod must not start without it. `optional: true` would
                // give an empty directory and a wagond that fails to bind,
                // which is a worse version of the same outcome.
                optional: Some(false),
            }),
            ..Default::default()
        });
    }
    volumes
}

/// The command that works out a pod's role before starting wagond.
///
/// A StatefulSet gives every pod the same spec, so the role cannot be set per
/// pod from here. The ordinal is in the pod's own hostname, which is stable
/// across restarts and rescheduling, so the pod derives its own role and
/// derives the same one every time -- which a label patched in after the pod
/// started would not, and which a downward-API field cannot give us, because
/// there is no field for "the number at the end of my name".
///
/// Returned as a whole command rather than appended to one, so that a cluster
/// with replication off runs the image's own entrypoint untouched.
fn role_command() -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        // `${HOSTNAME##*-}` is the ordinal. Replica 0 leads; everything else
        // follows and refuses writes.
        "if [ \"${HOSTNAME##*-}\" != \"0\" ]; then export WAGON_FOLLOWER=true; fi\n\
         exec /usr/local/bin/wagond"
            .to_string(),
    ]
}

fn ev(k: &str, v: &str) -> EnvVar {
    EnvVar {
        name: k.to_string(),
        value: Some(v.to_string()),
        ..Default::default()
    }
}

/// ConfigMap holding a human-readable rendering of the effective config plus
/// any declared index schemas.
///
/// The schemas are also applied to the running replicas over HTTP — see
/// `wagond::reconcile_indices` — so this copy is not how an index comes to
/// exist. It is here because the mounted file is what you can read out of a
/// pod that will not start, which is exactly when you want to know what the
/// operator thought the schema was.
pub fn config_map(cluster: &WagonCluster) -> ConfigMap {
    let mut data = BTreeMap::new();

    let rendered: String = env(cluster)
        .iter()
        .map(|e| format!("{}={}\n", e.name, e.value.clone().unwrap_or_default()))
        .collect();
    data.insert("wagon.env".to_string(), rendered);

    data.insert(
        "snapshot.retain".to_string(),
        cluster.spec.snapshot.retain.to_string(),
    );

    for index in &cluster.spec.indices {
        data.insert(format!("index.{}.json", index.name), index.schema.clone());
    }

    ConfigMap {
        metadata: meta(cluster, config_map_name(cluster)),
        data: Some(data),
        ..Default::default()
    }
}

/// A stable fingerprint of the ConfigMap contents, stamped onto the pod
/// template so that editing an index schema actually rolls the pods.
pub fn config_hash(cm: &ConfigMap) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Some(data) = &cm.data {
        for (k, v) in data {
            k.hash(&mut hasher);
            v.hash(&mut hasher);
        }
    }
    format!("{:016x}", hasher.finish())
}

/// Headless Service: stable per-pod DNS, `<pod>.<svc>.<ns>.svc`.
///
/// `publishNotReadyAddresses` is on deliberately. A replica restoring a
/// snapshot and replaying the log is not ready, but you still want to be able
/// to reach it by name — to read `/metrics` and watch replay progress, for
/// instance.
pub fn headless_service(cluster: &WagonCluster) -> Service {
    Service {
        metadata: meta(cluster, headless_service_name(cluster)),
        spec: Some(ServiceSpec {
            cluster_ip: Some("None".to_string()),
            publish_not_ready_addresses: Some(true),
            selector: Some(selector_labels(cluster)),
            ports: Some(vec![http_port()]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Client-facing Service. Every replica holds a full copy, so any ready replica
/// can answer any query and plain round-robin is correct. There is nothing to
/// route by.
pub fn client_service(cluster: &WagonCluster) -> Service {
    Service {
        metadata: meta(cluster, name(cluster)),
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".to_string()),
            selector: Some(selector_labels(cluster)),
            ports: Some(vec![http_port()]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn http_port() -> ServicePort {
    ServicePort {
        name: Some("http".to_string()),
        port: HTTP_PORT,
        target_port: Some(IntOrString::String("http".to_string())),
        protocol: Some("TCP".to_string()),
        ..Default::default()
    }
}

pub fn stateful_set(cluster: &WagonCluster, config_hash: &str) -> StatefulSet {
    let spec = &cluster.spec;

    let mut pod_labels = labels(cluster);
    pod_labels.extend(selector_labels(cluster));

    let mut pod_annotations = BTreeMap::new();
    pod_annotations.insert("wagon.sh/config-hash".to_string(), config_hash.to_string());
    pod_annotations.insert("prometheus.io/scrape".to_string(), "true".to_string());
    pod_annotations.insert("prometheus.io/port".to_string(), HTTP_PORT.to_string());
    pod_annotations.insert("prometheus.io/path".to_string(), "/metrics".to_string());

    let container = Container {
        name: "wagond".to_string(),
        image: Some(format!("{}:{}", spec.image, spec.version)),
        image_pull_policy: Some(
            spec.image_pull_policy
                .clone()
                .unwrap_or_else(|| "IfNotPresent".to_string()),
        ),
        ports: Some(vec![ContainerPort {
            name: Some("http".to_string()),
            container_port: HTTP_PORT,
            protocol: Some("TCP".to_string()),
            ..Default::default()
        }]),
        env: Some(env(cluster)),
        command: if spec.replication.enabled {
            Some(role_command())
        } else {
            None
        },
        resources: spec.resources.clone(),
        // Startup: the replica is restoring a snapshot and replaying the WAL.
        // This can take minutes on a large dataset, which is why it gets its own
        // probe with a long failure budget instead of a huge readiness delay —
        // once startup succeeds, the readiness probe reacts quickly again.
        startup_probe: Some(Probe {
            http_get: Some(http_get(cluster, "/readyz")),
            period_seconds: Some(10),
            timeout_seconds: Some(3),
            failure_threshold: Some(STARTUP_FAILURE_THRESHOLD),
            ..Default::default()
        }),
        readiness_probe: Some(Probe {
            http_get: Some(http_get(cluster, "/readyz")),
            period_seconds: Some(5),
            timeout_seconds: Some(3),
            success_threshold: Some(1),
            // Generous: a replica under a heavy commit can be slow to answer
            // without being broken, and pulling it out of the Service for a
            // single slow probe is worse than leaving it in.
            failure_threshold: Some(6),
            ..Default::default()
        }),
        // Liveness only asks "is the process wedged?". It must NOT be /readyz:
        // restarting a replica that is simply still replaying would restart it
        // forever.
        liveness_probe: Some(Probe {
            http_get: Some(http_get(cluster, "/healthz")),
            period_seconds: Some(10),
            timeout_seconds: Some(5),
            failure_threshold: Some(6),
            ..Default::default()
        }),
        lifecycle: Some(Lifecycle {
            // Pause after the pod leaves the Service endpoints so in-flight
            // requests drain, then let SIGTERM start the final commit and
            // snapshot. `sleep` rather than `exec sh -c sleep`: the runtime
            // image has no shell.
            pre_stop: Some(LifecycleHandler {
                sleep: Some(SleepAction { seconds: 10 }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            run_as_non_root: Some(true),
            run_as_user: Some(65532),
            capabilities: Some(k8s_openapi::api::core::v1::Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        volume_mounts: Some(volume_mounts(cluster)),
        ..Default::default()
    };

    let pod_spec = PodSpec {
        containers: vec![container],
        service_account_name: Some(name(cluster)),
        termination_grace_period_seconds: Some(TERMINATION_GRACE_SECONDS),
        security_context: Some(PodSecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(65532),
            run_as_group: Some(65532),
            fs_group: Some(65532),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        affinity: Some(anti_affinity(cluster)),
        topology_spread_constraints: Some(vec![TopologySpreadConstraint {
            max_skew: 1,
            topology_key: spec.scheduling.topology_key.clone(),
            when_unsatisfiable: "ScheduleAnyway".to_string(),
            label_selector: Some(LabelSelector {
                match_labels: Some(selector_labels(cluster)),
                ..Default::default()
            }),
            ..Default::default()
        }]),
        node_selector: if spec.scheduling.node_selector.is_empty() {
            None
        } else {
            Some(spec.scheduling.node_selector.clone())
        },
        tolerations: if spec.scheduling.tolerations.is_empty() {
            None
        } else {
            Some(spec.scheduling.tolerations.clone())
        },
        volumes: Some(volumes(cluster)),
        ..Default::default()
    };

    let mut storage_requests = BTreeMap::new();
    storage_requests.insert("storage".to_string(), Quantity(spec.storage.size.clone()));

    StatefulSet {
        metadata: meta(cluster, name(cluster)),
        spec: Some(StatefulSetSpec {
            replicas: Some(spec.replicas),
            service_name: Some(headless_service_name(cluster)),
            selector: LabelSelector {
                match_labels: Some(selector_labels(cluster)),
                ..Default::default()
            },
            // Replicas are independent full copies with no ordering
            // relationship — none of them is a primary, none bootstraps from
            // another. Starting them one at a time would just make a cold start
            // n times slower for no benefit.
            pod_management_policy: Some("Parallel".to_string()),
            update_strategy: Some(StatefulSetUpdateStrategy {
                type_: Some("RollingUpdate".to_string()),
                ..Default::default()
            }),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(pod_labels),
                    annotations: Some(pod_annotations),
                    ..Default::default()
                }),
                spec: Some(pod_spec),
            },
            volume_claim_templates: Some(vec![PersistentVolumeClaim {
                metadata: ObjectMeta {
                    name: Some("data".to_string()),
                    ..Default::default()
                },
                spec: Some(PersistentVolumeClaimSpec {
                    access_modes: Some(vec!["ReadWriteOnce".to_string()]),
                    storage_class_name: spec.storage.class_name.clone(),
                    resources: Some(VolumeResourceRequirements {
                        requests: Some(storage_requests),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn config_map_items(cluster: &WagonCluster) -> Vec<KeyToPath> {
    let mut items = vec![
        KeyToPath {
            key: "wagon.env".to_string(),
            path: "wagon.env".to_string(),
            ..Default::default()
        },
        KeyToPath {
            key: "snapshot.retain".to_string(),
            path: "snapshot.retain".to_string(),
            ..Default::default()
        },
    ];
    for index in &cluster.spec.indices {
        items.push(KeyToPath {
            key: format!("index.{}.json", index.name),
            path: format!("indices/{}.json", index.name),
            ..Default::default()
        });
    }
    items
}

/// Spread the copies over nodes.
///
/// There is no correctness argument here, only availability: every replica is a
/// complete, self-sufficient copy, so two on one node is not *wrong*, it just
/// means one node failure takes out two copies at once.
fn anti_affinity(cluster: &WagonCluster) -> Affinity {
    let term = PodAffinityTerm {
        label_selector: Some(LabelSelector {
            match_labels: Some(selector_labels(cluster)),
            ..Default::default()
        }),
        topology_key: cluster.spec.scheduling.topology_key.clone(),
        ..Default::default()
    };

    let pod_anti_affinity = if cluster.spec.scheduling.require_node_anti_affinity {
        PodAntiAffinity {
            required_during_scheduling_ignored_during_execution: Some(vec![term]),
            ..Default::default()
        }
    } else {
        PodAntiAffinity {
            preferred_during_scheduling_ignored_during_execution: Some(vec![
                WeightedPodAffinityTerm {
                    weight: 100,
                    pod_affinity_term: term,
                },
            ]),
            ..Default::default()
        }
    };

    Affinity {
        pod_anti_affinity: Some(pod_anti_affinity),
        ..Default::default()
    }
}

/// A probe target on the pod's own HTTP port.
///
/// The scheme follows [`serves_tls`] for the same reason the peer addresses do:
/// the kubelet opens the connection itself, and a plain-HTTP probe against a
/// port serving TLS does not fail politely. It fails every time, so the pod
/// never becomes Ready, the liveness probe restarts it, and the pod logs show
/// a TLS handshake error from an address you cannot tie to anything --
/// the kubelet is not in the peer list and has no pod name.
///
/// `HTTPS` here only means "speak TLS". The kubelet does not verify the
/// certificate for either scheme, so a self-signed or cluster-CA certificate
/// probes the same as a public one; that is Kubernetes' behaviour, not a
/// choice made here.
fn http_get(cluster: &WagonCluster, path: &str) -> HTTPGetAction {
    HTTPGetAction {
        path: Some(path.to_string()),
        port: IntOrString::String("http".to_string()),
        scheme: Some(if serves_tls(cluster) { "HTTPS" } else { "HTTP" }.to_string()),
        ..Default::default()
    }
}

/// ServiceAccount for the wagond pods. It needs no RBAC of its own: wagond does
/// not talk to the Kubernetes API.
pub fn service_account(cluster: &WagonCluster) -> k8s_openapi::api::core::v1::ServiceAccount {
    k8s_openapi::api::core::v1::ServiceAccount {
        metadata: meta(cluster, name(cluster)),
        automount_service_account_token: Some(false),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::{SchedulingSpec, WagonClusterSpec, WalSync};

    fn cluster() -> WagonCluster {
        let mut c = WagonCluster::new(
            "demo",
            WagonClusterSpec {
                replicas: 3,
                image: "ghcr.io/wagonse/wagond".into(),
                version: "0.1.0".into(),
                image_pull_policy: None,
                replication: Default::default(),
                storage: Default::default(),
                resources: None,
                config: Default::default(),
                indices: vec![],
                snapshot: Default::default(),
                failover: Default::default(),
                scheduling: Default::default(),
                tls: Default::default(),
                labels: Default::default(),
            },
        );
        c.metadata.namespace = Some("search".into());
        c.metadata.uid = Some("1234".into());
        c
    }

    #[test]
    fn statefulset_is_shaped_right() {
        let c = cluster();
        let sts = stateful_set(&c, "abc");
        let spec = sts.spec.unwrap();
        assert_eq!(spec.replicas, Some(3));
        assert_eq!(spec.service_name.as_deref(), Some("demo-headless"));
        assert_eq!(spec.pod_management_policy.as_deref(), Some("Parallel"));
        assert_eq!(spec.volume_claim_templates.unwrap().len(), 1);

        // The selector must not carry the version: it is immutable, so an
        // upgrade would otherwise require deleting the StatefulSet.
        let selector = spec.selector.match_labels.unwrap();
        assert!(!selector.contains_key("app.kubernetes.io/version"));
    }

    #[test]
    fn liveness_is_healthz_and_readiness_is_readyz() {
        let c = cluster();
        let sts = stateful_set(&c, "abc");
        let container = &sts.spec.unwrap().template.spec.unwrap().containers[0];
        assert_eq!(
            container
                .liveness_probe
                .as_ref()
                .unwrap()
                .http_get
                .as_ref()
                .unwrap()
                .path
                .as_deref(),
            Some("/healthz")
        );
        assert_eq!(
            container
                .readiness_probe
                .as_ref()
                .unwrap()
                .http_get
                .as_ref()
                .unwrap()
                .path
                .as_deref(),
            Some("/readyz")
        );
        assert_eq!(
            container.startup_probe.as_ref().unwrap().failure_threshold,
            Some(STARTUP_FAILURE_THRESHOLD)
        );
    }

    #[test]
    fn env_follows_the_spec() {
        let mut c = cluster();
        c.spec.config.commit_interval_ms = 250;
        c.spec.config.wal_sync = WalSync::Always;
        c.spec.snapshot.enabled = false;
        let vars: BTreeMap<_, _> = env(&c)
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect();
        assert_eq!(vars["WAGON_COMMIT_INTERVAL_MS"], "250");
        assert_eq!(vars["WAGON_WAL_SYNC"], "always");
        assert_eq!(vars["WAGON_SNAPSHOT_INTERVAL_S"], "0");
        assert_eq!(vars["WAGON_DATA_DIR"], DATA_DIR);
    }

    /// Without this, an index whose `shard_nodes` names another pod is
    /// refused when it opens, so a placed index cannot be created at all and
    /// failover has nothing to fail over.
    #[test]
    fn every_pod_is_given_the_address_of_every_other() {
        let c = cluster(); // three replicas, namespace `search`
        assert_eq!(
            env_map(&c)["WAGON_PEERS"],
            "demo-0=http://demo-0.demo-headless.search.svc:8080,\
             demo-1=http://demo-1.demo-headless.search.svc:8080,\
             demo-2=http://demo-2.demo-headless.search.svc:8080"
        );
    }

    /// The ids have to be the names an index's `shard_nodes` uses, which are
    /// pod names, because that is what wagond's `--node-id` defaults to.
    #[test]
    fn the_peer_ids_are_the_pod_names_the_placement_uses() {
        let c = cluster();
        for (ordinal, entry) in peers(&c).split(',').enumerate() {
            let (id, url) = entry.split_once('=').expect("id=url");
            assert_eq!(id, format!("demo-{ordinal}"));
            // The same host the operator's own client builds for that pod.
            assert!(
                url.ends_with(&format!(
                    "{}:8080",
                    crate::wagond::Node::pod(
                        "demo",
                        ordinal as i32,
                        "demo-headless",
                        "search",
                        8080
                    )
                    .host
                )),
                "{entry}"
            );
        }
    }

    /// A list of one pod, naming itself, teaches the engine nothing — and
    /// not emitting it is what keeps an operator upgrade from rolling every
    /// existing single-node deployment.
    #[test]
    fn a_single_replica_cluster_gets_no_peer_list_at_all() {
        let mut c = cluster();
        c.spec.replicas = 1;
        assert!(!env_map(&c).contains_key("WAGON_PEERS"));
    }

    #[test]
    fn a_user_supplied_peer_list_replaces_the_generated_one() {
        let mut c = cluster();
        c.spec.config.extra_env.insert(
            "WAGON_PEERS".into(),
            "demo-0=http://elsewhere:9200".to_string(),
        );
        assert_eq!(env_map(&c)["WAGON_PEERS"], "demo-0=http://elsewhere:9200");
        // And exactly once: two entries with one name in a container's env
        // is undefined behaviour dressed as configuration.
        assert_eq!(
            env(&c).iter().filter(|e| e.name == "WAGON_PEERS").count(),
            1
        );
    }

    #[test]
    fn peers_are_https_when_the_pods_serve_tls() {
        let mut c = cluster();
        c.spec
            .config
            .extra_env
            .insert("WAGON_TLS_CERT".into(), "/etc/tls/tls.crt".into());
        c.spec
            .config
            .extra_env
            .insert("WAGON_TLS_KEY".into(), "/etc/tls/tls.key".into());
        assert!(peers(&c).starts_with("demo-0=https://"), "{}", peers(&c));
        assert!(!peers(&c).contains("http://"), "{}", peers(&c));
    }

    fn with_cert_secret() -> WagonCluster {
        let mut c = cluster();
        c.spec.tls.cert_secret = Some(crate::crd::ServingCertRef {
            name: "wagond-tls".into(),
            cert_key: "tls.crt".into(),
            key_key: "tls.key".into(),
        });
        c
    }

    /// `spec.tls.certSecret` is the only way a certificate can get *into* a
    /// pod through this CRD, so it has to do all three things: mount the
    /// Secret, point wagond at the files, and make everything that reads
    /// `serves_tls` agree that this cluster is now HTTPS.
    #[test]
    fn a_serving_cert_secret_is_mounted_and_pointed_at() {
        let c = with_cert_secret();

        let vars = env_map(&c);
        assert_eq!(vars["WAGON_TLS_CERT"], "/etc/wagon-tls/tls.crt");
        assert_eq!(vars["WAGON_TLS_KEY"], "/etc/wagon-tls/tls.key");
        assert!(serves_tls(&c), "the pods serve TLS once there is a cert");
        assert!(peers(&c).contains("https://"), "{}", peers(&c));

        let sts = stateful_set(&c, "abc");
        let pod = sts.spec.unwrap().template.spec.unwrap();
        let volume = pod
            .volumes
            .unwrap()
            .into_iter()
            .find(|v| v.name == "tls")
            .expect("a tls volume");
        let secret = volume.secret.expect("from a Secret");
        assert_eq!(secret.secret_name.as_deref(), Some("wagond-tls"));
        assert_eq!(
            secret.optional,
            Some(false),
            "the pod must not start without it"
        );
        assert_eq!(
            secret.default_mode,
            Some(0o400),
            "a private key is not 0644"
        );

        let mount = pod.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "tls")
            .expect("a tls mount");
        assert_eq!(mount.mount_path, "/etc/wagon-tls");
        assert_eq!(mount.read_only, Some(true));
        assert!(
            !mount.mount_path.starts_with(&format!("{CONFIG_DIR}/")),
            "the Secret must not be mounted inside the ConfigMap volume"
        );
    }

    /// Turning TLS on has to roll the pods, or they go on serving cleartext
    /// while the peer URLs and the probes say `https`. The ConfigMap hash is
    /// what does it, so the rendered env has to be in the ConfigMap.
    #[test]
    fn adding_a_serving_cert_changes_the_config_hash() {
        let before = config_hash(&config_map(&cluster()));
        let after = config_hash(&config_map(&with_cert_secret()));
        assert_ne!(before, after);
    }

    /// `config.extraEnv` is documented as applied last and winning. A path
    /// override must not produce two `WAGON_TLS_CERT` entries, which is a
    /// thing Kubernetes permits and nothing defines.
    #[test]
    fn an_extra_env_path_override_replaces_the_rendered_one() {
        let mut c = with_cert_secret();
        c.spec
            .config
            .extra_env
            .insert("WAGON_TLS_CERT".into(), "/etc/wagon-tls/chain.pem".into());

        let names: Vec<_> = env(&c)
            .into_iter()
            .filter(|e| e.name == "WAGON_TLS_CERT")
            .collect();
        assert_eq!(names.len(), 1, "exactly one entry: {names:?}");
        assert_eq!(names[0].value.as_deref(), Some("/etc/wagon-tls/chain.pem"));
        // The key was not overridden, so it still comes from the Secret.
        assert_eq!(env_map(&c)["WAGON_TLS_KEY"], "/etc/wagon-tls/tls.key");
    }

    /// A cluster that says nothing about TLS must render exactly what it
    /// always did: three volume mounts, two volumes, no `WAGON_TLS_*`.
    #[test]
    fn a_cluster_without_tls_renders_no_tls_anything() {
        let c = cluster();
        assert!(!serves_tls(&c));
        let vars = env_map(&c);
        assert!(!vars.contains_key("WAGON_TLS_CERT"));
        assert!(!vars.contains_key("WAGON_TLS_KEY"));

        let sts = stateful_set(&c, "abc");
        let pod = sts.spec.unwrap().template.spec.unwrap();
        assert_eq!(pod.volumes.unwrap().len(), 2);
        assert_eq!(pod.containers[0].volume_mounts.as_ref().unwrap().len(), 3);
    }

    /// Every scheme a probe can carry, for every probe. The kubelet dials
    /// these itself, so a plain-HTTP probe against a TLS port never succeeds
    /// and the pod never becomes Ready — a cluster that is wholly broken by
    /// a setting that reads like it only concerns clients.
    #[test]
    fn probe_schemes_follow_whether_the_pods_serve_tls() {
        fn schemes(c: &WagonCluster) -> Vec<String> {
            let sts = stateful_set(c, "abc");
            let container = sts
                .spec
                .unwrap()
                .template
                .spec
                .unwrap()
                .containers
                .remove(0);
            [
                container.startup_probe,
                container.readiness_probe,
                container.liveness_probe,
            ]
            .into_iter()
            .map(|p| p.unwrap().http_get.unwrap().scheme.unwrap())
            .collect()
        }

        assert_eq!(schemes(&cluster()), vec!["HTTP", "HTTP", "HTTP"]);

        let mut tls = cluster();
        tls.spec
            .config
            .extra_env
            .insert("WAGON_TLS_CERT".into(), "/etc/tls/tls.crt".into());
        assert_eq!(schemes(&tls), vec!["HTTPS", "HTTPS", "HTTPS"]);

        // The key alone is enough: `serves_tls` is deliberately an `||`, so a
        // half-written config probes as TLS rather than as plain HTTP. wagond
        // refuses to start with one of the two, and a probe that matched the
        // *missing* half would describe a server that never exists.
        let mut key_only = cluster();
        key_only
            .spec
            .config
            .extra_env
            .insert("WAGON_TLS_KEY".into(), "/etc/tls/tls.key".into());
        assert_eq!(schemes(&key_only), vec!["HTTPS", "HTTPS", "HTTPS"]);
    }

    /// Every rendered object has to be a pure function of the spec, or
    /// server-side apply would roll the pods on a timer.
    #[test]
    fn the_peer_list_is_deterministic() {
        assert_eq!(peers(&cluster()), peers(&cluster()));
    }

    #[test]
    fn owner_references_are_set() {
        let c = cluster();
        let sts = stateful_set(&c, "abc");
        let owners = sts.metadata.owner_references.unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].kind, "WagonCluster");
        assert_eq!(owners[0].controller, Some(true));
    }

    #[test]
    fn config_hash_changes_with_index_schemas() {
        let c = cluster();
        let before = config_hash(&config_map(&c));
        let mut c2 = cluster();
        c2.spec.indices.push(crate::crd::IndexSpec {
            name: "products".into(),
            schema: r#"{"fields":[]}"#.into(),
        });
        assert_ne!(before, config_hash(&config_map(&c2)));
    }

    /// Scaling a multi-replica cluster now rolls the pods, and that is a
    /// deliberate change rather than an accident of hashing.
    ///
    /// The peer list is part of the rendered environment, so adding a pod
    /// changes it, which changes the ConfigMap hash on the pod template.
    /// The pods have to restart: an existing node with no address for the
    /// new one would refuse to open any index that places a shard there,
    /// and would skip it when shipping writes. A rollout that teaches them
    /// is the cheap half of that trade.
    ///
    /// A single-replica cluster is unaffected — it has no peer list — so
    /// scaling 1 -> 2 rolls one pod that was going to be rewritten anyway.
    #[test]
    fn adding_a_pod_changes_the_peer_list_and_therefore_rolls_the_others() {
        let mut three = cluster();
        three.spec.replicas = 3;
        let mut four = cluster();
        four.spec.replicas = 4;
        assert_ne!(
            config_hash(&config_map(&three)),
            config_hash(&config_map(&four))
        );

        let mut one = cluster();
        one.spec.replicas = 1;
        let mut one_again = cluster();
        one_again.spec.replicas = 1;
        assert_eq!(
            config_hash(&config_map(&one)),
            config_hash(&config_map(&one_again)),
            "a steady-state pass must still not look like a change"
        );
    }

    /// Environment of the single container, as a map.
    fn env_map(c: &WagonCluster) -> BTreeMap<String, String> {
        env(c)
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect()
    }

    #[test]
    fn replication_off_leaves_the_entrypoint_alone() {
        let c = cluster();
        let sts = stateful_set(&c, "abc");
        let container = &sts
            .spec
            .as_ref()
            .unwrap()
            .template
            .spec
            .as_ref()
            .unwrap()
            .containers[0];
        assert!(
            container.command.is_none(),
            "a single-node cluster should run the image's own entrypoint"
        );
        let vars = env_map(&c);
        assert!(!vars.contains_key("WAGON_KAFKA_BROKERS"));
        assert!(!vars.contains_key("WAGON_KAFKA_TOPIC_PREFIX"));
    }

    #[test]
    fn replication_on_passes_the_brokers_and_derives_the_role() {
        let mut c = cluster();
        c.spec.replication.enabled = true;
        c.spec.replication.brokers = vec!["a:9092".into(), "b:9092".into()];
        c.spec.replication.topic_prefix = "shop".into();

        let vars = env_map(&c);
        assert_eq!(vars["WAGON_KAFKA_BROKERS"], "a:9092,b:9092");
        assert_eq!(vars["WAGON_KAFKA_TOPIC_PREFIX"], "shop");
        // Not set here: it is worked out per pod from the ordinal, because a
        // StatefulSet gives every pod the same spec.
        assert!(!vars.contains_key("WAGON_FOLLOWER"));

        let sts = stateful_set(&c, "abc");
        let container = &sts
            .spec
            .as_ref()
            .unwrap()
            .template
            .spec
            .as_ref()
            .unwrap()
            .containers[0];
        let cmd = container.command.as_ref().expect("a role-deriving command");
        let script = cmd.last().unwrap();
        assert!(script.contains("HOSTNAME##*-"), "{script}");
        assert!(script.contains("WAGON_FOLLOWER=true"), "{script}");
        assert!(
            script.contains("exec "),
            "must exec, or signals go to the shell: {script}"
        );
    }

    // A WagonCluster that never mentions scheduling -- which is the minimal
    // example, and most real ones -- used to reach the API server with
    // `topologyKey: ""`, because `SchedulingSpec` derived its `Default` and
    // the empty string became the CRD's structural default. The StatefulSet
    // was then created and the pod never was: the StatefulSet controller
    // rejects an empty topologyKey outright. Nothing in the operator noticed;
    // the cluster reported Progressing forever.
    //
    // Both halves are asserted, because fixing either alone leaves it broken:
    // the default the API server stamps, and the value that reaches the pod
    // template.
    #[test]
    fn a_cluster_that_says_nothing_about_scheduling_still_gets_a_real_topology_key() {
        assert!(
            !SchedulingSpec::default().topology_key.is_empty(),
            "a derived Default here becomes the CRD's structural default, and \
             an empty topologyKey makes every pod invalid"
        );

        let sts = stateful_set(&cluster(), "hash");
        let pod = sts.spec.unwrap().template.spec.unwrap();

        let term = &pod
            .affinity
            .unwrap()
            .pod_anti_affinity
            .unwrap()
            .preferred_during_scheduling_ignored_during_execution
            .unwrap()[0]
            .pod_affinity_term;
        assert!(
            !term.topology_key.is_empty(),
            "anti-affinity topologyKey is empty"
        );

        for c in pod.topology_spread_constraints.unwrap() {
            assert!(
                !c.topology_key.is_empty(),
                "spread constraint topologyKey is empty"
            );
        }
    }

    #[test]
    fn the_problem_check_catches_each_way_of_getting_it_wrong() {
        use crate::crd::ReplicationSpec;
        let off = ReplicationSpec::default();
        assert!(off.problem(1).is_none());
        assert!(off.problem(3).unwrap().contains("diverge"));

        let no_brokers = ReplicationSpec {
            enabled: true,
            ..Default::default()
        };
        assert!(no_brokers.problem(3).unwrap().contains("brokers"));

        let blank_brokers = ReplicationSpec {
            enabled: true,
            brokers: vec!["  ".into()],
            topic_prefix: "wagon".into(),
        };
        assert!(blank_brokers.problem(3).unwrap().contains("brokers"));

        let no_prefix = ReplicationSpec {
            enabled: true,
            brokers: vec!["a:9092".into()],
            topic_prefix: "  ".into(),
        };
        assert!(no_prefix.problem(3).unwrap().contains("topicPrefix"));

        let good = ReplicationSpec {
            enabled: true,
            brokers: vec!["a:9092".into()],
            topic_prefix: "wagon".into(),
        };
        assert!(good.problem(3).is_none());
        // One replica with replication on is unusual but not wrong: it is a
        // leader with no followers yet, which is what scaling up starts from.
        assert!(good.problem(1).is_none());
    }
}
