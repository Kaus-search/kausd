//! Configuration. Every flag is also an environment variable, so the same
//! binary is configured identically from a shell, a systemd unit and a
//! Kubernetes manifest.

use clap::{Parser, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "lower")]
pub enum WalSync {
    /// fsync every append. Slowest, loses nothing.
    Always,
    /// fsync on the commit tick. Loses at most one interval on a hard kill.
    Interval,
    /// Never fsync; rely on the page cache. For throwaway and test instances.
    Never,
}

/// Whether making a document searchable also puts it on the platter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum IndexSync {
    /// Every commit fsyncs. Tantivy's own behaviour, and the default. It
    /// buys nothing the write-ahead log has not already bought; the reason
    /// it is still the default is under `on-demand`.
    EveryCommit,
    /// A commit is visible only; the device flush is skipped, which makes
    /// indexing throughput independent of the shard count.
    ///
    /// Durability comes from the write-ahead log and from snapshots, which
    /// is where it came from before: the live index directory is replaced
    /// wholesale on every boot that finds a snapshot, and replayed into from
    /// offset zero on every boot that does not. An index directory left
    /// unsynced carries a marker saying so and is discarded at boot, which
    /// means a restart always rebuilds the index from the snapshot and the
    /// log -- including a clean one.
    ///
    /// Not the default, and the reason is a measurement. It is worth +25.9%
    /// at sixteen shards on macOS, where an fsync is a full device cache
    /// flush; the shard-count penalty it removes is -27.4% there and between
    /// -2.7% and -5.7% on a Linux Xeon. Measure your own machine before you
    /// turn it on. See `docs/throughput.md`.
    OnDemand,
}

impl From<IndexSync> for wagon_index::Durability {
    fn from(s: IndexSync) -> Self {
        match s {
            IndexSync::OnDemand => wagon_index::Durability::OnDemand,
            IndexSync::EveryCommit => wagon_index::Durability::EveryCommit,
        }
    }
}

/// Which implementation of `wagon_api::Engine` serves requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "lower")]
pub enum EngineKind {
    /// The real engine: Tantivy, the counter and document stores, the
    /// write-ahead log and snapshots.
    Tantivy,
    /// The in-memory reference implementation. Same HTTP surface, naive
    /// matcher, no Tantivy. Useful for comparing behaviour and for tests; it is
    /// not what you want in production.
    Mem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "lower")]
pub enum LogFormat {
    Text,
    Json,
}

/// What a client certificate has to be for a TLS connection to be accepted.
///
/// Only consulted when `--tls-client-ca` names a bundle. Without one there is
/// no client authentication at all, which is the default and what every
/// existing deployment gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "lower")]
pub enum ClientAuth {
    /// No certificate, no connection. What `--tls-client-ca` means unless
    /// you say otherwise.
    Required,
    /// A certificate is verified against the bundle when one is offered, and
    /// a client that offers none still connects. For rolling mTLS out across
    /// a fleet that cannot be changed all at once; it is not a security
    /// boundary on its own, because declining to send a certificate is
    /// something any client can do.
    Optional,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "wagond",
    about = "Wagon search engine server",
    version,
    long_about = "Single-node search engine. Opens the data directory, restores the latest \
                  snapshot, replays the WAL tail, and only then serves traffic."
)]
pub struct Config {
    /// Directory holding schemas, the WAL and snapshots.
    #[arg(long, env = "WAGON_DATA_DIR", default_value = "./data")]
    pub data_dir: PathBuf,

    /// Address to listen on.
    #[arg(long, env = "WAGON_ADDR", default_value = "0.0.0.0:8080")]
    pub addr: String,

    /// Also serve the socket transport on this address. Off unless set.
    ///
    /// A second listener, on its own port, speaking length-prefixed frames
    /// over one long-lived connection instead of one HTTP request per
    /// request. The HTTP port is unaffected and stays the default: this is
    /// additive, and a deployment that does not set this flag behaves
    /// exactly as it did before.
    ///
    /// Worth setting for a client issuing thousands of small requests a
    /// second, where HTTP/1.1's framing and header parsing is a real share
    /// of a three-millisecond search. Not worth setting for anything else:
    /// it is a second port to reach, to firewall and to think about, and it
    /// has no TLS of its own, so on an untrusted network it needs a tunnel
    /// that `--tls-cert` would not have needed. Authentication,
    /// authorization, rate limiting and the cost limits all apply exactly
    /// as they do over HTTP -- the same router answers both.
    ///
    /// The protocol is in docs/socket-protocol.md.
    #[arg(long, env = "WAGON_SOCKET_ADDR")]
    pub socket_addr: Option<String>,

    /// Socket connections this node will hold open at once.
    ///
    /// Each one costs a task, a read buffer and up to 256 outstanding
    /// requests, so this is the knob that bounds what the transport can cost
    /// when every client misbehaves at once. Over the cap a connection is
    /// accepted only far enough to be told why it is being closed, which is
    /// kinder than a reset the client has to guess at.
    ///
    /// The right number is the number of client processes you expect, not
    /// the number of requests: a client that needs more throughput should
    /// pipeline on the connection it has rather than open another.
    #[arg(long, env = "WAGON_SOCKET_MAX_CONNECTIONS", default_value_t = 1024)]
    pub socket_max_connections: usize,

    /// Largest socket frame this node will read, in bytes.
    ///
    /// A frame says its own length before it sends its body, so this is a
    /// cap on what a client can make the server allocate before it has
    /// proved anything about itself. A frame over it is refused -- the
    /// client gets one error frame saying so and the connection closes,
    /// because the server has not read the oversized payload and so no
    /// longer knows where the next frame begins.
    ///
    /// The default, 64 MiB, is a large bulk body and far more than any
    /// search. Raise it only if you have a bulk request that genuinely needs
    /// it; the alternative, splitting the batch, is what this transport is
    /// cheap at.
    #[arg(long, env = "WAGON_SOCKET_MAX_FRAME_BYTES", default_value_t = wagon_api::socket::wire::DEFAULT_MAX_FRAME_BYTES)]
    pub socket_max_frame_bytes: u32,

    /// How often the index commits, making writes searchable.
    #[arg(long, env = "WAGON_COMMIT_INTERVAL_MS", default_value_t = 1000)]
    pub commit_interval_ms: u64,

    /// How often a snapshot is taken. 0 disables periodic snapshots; one is
    /// still taken on shutdown.
    #[arg(long, env = "WAGON_SNAPSHOT_INTERVAL_S", default_value_t = 300)]
    pub snapshot_interval_s: u64,

    /// WAL durability.
    /// Size at which the write-ahead log rolls to a new segment.
    ///
    /// A checkpoint retires whole closed segments, never part of one and never the
    /// active one, so this is also the floor on how much log an index holds however
    /// often it snapshots. Smaller means more files and finer reclamation.
    #[arg(long, env = "WAGON_WAL_SEGMENT_BYTES", default_value_t = wagon_ingest::DEFAULT_SEGMENT_MAX_BYTES)]
    pub wal_segment_bytes: u64,

    #[arg(long, env = "WAGON_WAL_SYNC", value_enum, default_value_t = WalSync::Interval)]
    pub wal_sync: WalSync,

    /// Whether an index commit is also a device flush. See [`IndexSync`].
    #[arg(long, env = "WAGON_INDEX_SYNC", value_enum, default_value_t = IndexSync::EveryCommit)]
    pub index_sync: IndexSync,

    /// `text` for humans, `json` for container log pipelines.
    #[arg(long, env = "WAGON_LOG_FORMAT", value_enum, default_value_t = LogFormat::Text)]
    pub log_format: LogFormat,

    /// Level or full `RUST_LOG`-style filter, e.g. `info,wagon_api=debug`.
    #[arg(long, env = "WAGON_LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Which engine implementation to run.
    #[arg(long, env = "WAGON_ENGINE", value_enum, default_value_t = EngineKind::Tantivy)]
    pub engine: EngineKind,

    /// Threads one search may spread its segments across.
    ///
    /// `1`, the default, gives each query one core and lets the box's throughput
    /// come from answering many at once. A higher number cuts the latency of a
    /// single query over many segments at the cost of cores other queries would
    /// have used; `0` means one per available core.
    #[arg(long, env = "WAGON_SEARCH_THREADS", default_value_t = 1)]
    pub search_threads: usize,

    /// Tantivy indexing threads per index.
    ///
    /// Each one seals a segment of its own at every commit, so one per core --
    /// Tantivy's default, and what this used to be -- left a commit scattered
    /// across as many segments as the box has cores, and every later query paid
    /// the per-segment overhead. They also compete with the request path for
    /// those cores. Measured on eight cores, dropping to `2` indexed 1.65x
    /// faster and left two segments where eight threads left nine.
    ///
    /// Raise it if indexing is your bottleneck and queries are not; `0` means
    /// one per available core.
    #[arg(long, env = "WAGON_WRITER_THREADS", default_value_t = 2)]
    pub writer_threads: usize,

    /// Megabytes of indexing buffer **per shard**, divided across that
    /// shard's indexing threads.
    ///
    /// Note the asymmetry with `--writer-threads`, which is a budget for the
    /// whole index and is divided between its shards. This is not: an index
    /// with eight shards and `--writer-heap-mb 2048` holds 16 GB of
    /// indexing buffer, not 2 GB. Plan memory from the product, not the
    /// number typed here.
    ///
    /// A thread seals a segment when its share fills, so this and
    /// `--writer-threads` together decide how large a segment gets and how
    /// much there is to merge afterwards. Tantivy refuses less than about
    /// 15 MB a thread and more than 4 GB a thread; too small for the thread
    /// count is raised to meet it rather than failing to start, and the raise
    /// is logged. Too large is refused when the index is created, naming the
    /// arena -- eight shards, sixteen threads and 8192 MB gives two threads a
    /// shard with 4096 MB each, which is over that ceiling.
    ///
    /// `0` keeps the built-in default of 128 MB.
    #[arg(long, env = "WAGON_WRITER_HEAP_MB", default_value_t = 0)]
    pub writer_heap_mb: usize,

    /// Most document-store records to keep in memory per shard. `0` keeps
    /// every one of them, which is the default and what earlier versions did.
    ///
    /// The document store holds one small entry per document -- about 130
    /// bytes once bodies have been compacted to disk -- and that is the only
    /// part of this engine whose memory grows with document count. The
    /// inverted index is memory-mapped and was never required to fit.
    ///
    /// Set, the store becomes a cache over the index: an evicted record is
    /// rebuilt from the index on the next read or write, body and version
    /// both. Resident memory then stops tracking the corpus -- measured flat
    /// at 8 MB from 300 thousand to 2 million documents. It also stops
    /// document-store snapshots working, because a snapshot of a cache is a
    /// file that looks complete and is not; the index is what to back up.
    ///
    /// Not worth setting below a few tens of millions of documents per
    /// shard. See `docs/memory.md`.
    #[arg(long, env = "WAGON_DOC_CACHE_ENTRIES", default_value_t = 0)]
    pub doc_cache_entries: usize,

    /// Resident document-store memory per shard, in bytes. `0` is no budget.
    ///
    /// The byte-denominated form of `--doc-cache-entries`, and usually the
    /// one you want: a record count bounds how many documents are resident,
    /// so the memory it implies depends on how large they are -- which is a
    /// property of the data rather than of the machine being sized.
    ///
    /// Counts bodies on the heap plus an estimate of per-record overhead. A
    /// spilled body is on disk and is not counted. Set both and whichever
    /// binds first wins.
    #[arg(long, env = "WAGON_DOC_CACHE_BYTES", default_value_t = 0)]
    pub doc_cache_bytes: u64,

    /// Write streams per index.
    ///
    /// A stream is one write-ahead log, one writer and one apply gate. A write
    /// goes to a stream chosen by hashing its document id, so a document keeps
    /// all its history in one stream and its own writes stay ordered. Streams
    /// do not wait on each other, and they all feed one index, so searching,
    /// scoring and aggregation are unchanged.
    ///
    /// One stream is the historical behaviour, and is why indexing used a
    /// single core's worth of work however many were free: every write in the
    /// process queued for the same lock.
    ///
    /// The count is part of the on-disk layout -- each stream has its own WAL
    /// directory -- so it cannot be changed on an index that already has data.
    /// Starting with a different one is refused rather than silently reading
    /// a document's history out of the wrong log. Not available with
    /// `--kafka-brokers`: a replicated index has one log.
    #[arg(long, env = "WAGON_WRITE_STREAMS", default_value_t = 1)]
    pub write_streams: usize,

    /// Snapshots kept per index. Older ones are pruned after each new one.
    #[arg(long, env = "WAGON_SNAPSHOT_RETAIN", default_value_t = 3)]
    pub snapshot_retain: usize,

    /// Replicate through a bucket instead of node to node, naming a
    /// repository registered with `PUT /v1/_snapshot/{repo}`.
    ///
    /// The default, unset, is the other mode: the node leading a shard
    /// pushes every write to every copy and waits for all of them before
    /// answering the client, so a copy is never behind and a write costs a
    /// round trip per copy.
    ///
    /// Set, the leader instead writes its segments to the repository and
    /// the other nodes read them from there. A write then costs what a
    /// single-node write costs, durability becomes the bucket's problem
    /// rather than a question of how many machines hold a copy, and a
    /// follower is behind by up to `--publish-interval` plus
    /// `--poll-interval`. Right for logs and archives; wrong for anything
    /// that has to read its own write from a different node.
    #[arg(long, env = "WAGON_REPLICATION_REPO")]
    pub replication_repo: Option<String>,

    /// How often a leader publishes a shard that has moved on, in seconds.
    #[arg(long, env = "WAGON_PUBLISH_INTERVAL_S", default_value_t = 30)]
    pub publish_interval_s: u64,

    /// How often a follower looks in the bucket for a newer generation, in
    /// seconds. Each tick is one listing per followed shard, which is what
    /// this mode costs to run when nothing is happening.
    #[arg(long, env = "WAGON_POLL_INTERVAL_S", default_value_t = 15)]
    pub poll_interval_s: u64,

    /// Secret that search cursors are signed with. Replicas serving the same
    /// index must share one, or a cursor issued by one is rejected by another.
    /// Unset generates a process-local key.
    #[arg(long, env = "WAGON_CURSOR_SECRET")]
    pub cursor_secret: Option<String>,

    /// Brokers to put the write log on, comma-separated, e.g.
    /// `redpanda-0:9092,redpanda-1:9092`.
    ///
    /// Unset keeps the log on this machine, which is standalone mode: durable,
    /// but not replicable, because a second node would have no way to see this
    /// one's writes.
    #[arg(long, env = "WAGON_KAFKA_BROKERS", value_delimiter = ',')]
    pub kafka_brokers: Option<Vec<String>>,

    /// Prefix for each index's topic, which is `{prefix}.{index}`.
    ///
    /// One topic per index, so offsets and checkpoints stay per index exactly
    /// as they are with a local log. Each must exist with exactly one
    /// partition: records in different partitions have no order relative to
    /// each other, and replicas would diverge without reporting anything.
    #[arg(long, env = "WAGON_KAFKA_TOPIC_PREFIX", default_value = "wagon")]
    pub kafka_topic_prefix: String,

    /// Run as a follower: serve reads, follow the log, refuse writes.
    ///
    /// Not a degraded leader. Exactly one node per index appends, however many
    /// are running, which is how one-writer-per-index survives being more than
    /// one process. Needs `--kafka-brokers`: there is nothing to follow on a
    /// log only this machine can see.
    #[arg(long, env = "WAGON_FOLLOWER", default_value_t = false)]
    pub follower: bool,

    /// This node's name: it breaks a tie between two nodes promoted against
    /// the same log offset, and it says which shards of a distributed index
    /// this node holds -- the ones whose entry in the index's `shard_nodes`
    /// is this string.
    ///
    /// Defaults to the hostname, which in a StatefulSet is the pod name and so
    /// differs between replicas and survives a restart. Two nodes sharing one
    /// name is not catastrophic -- it only matters when both are promoted at
    /// the same offset -- but it removes the only thing that would separate
    /// them, so it is worth setting deliberately if the hostname is not
    /// unique.
    #[arg(long, env = "WAGON_NODE_ID")]
    pub node_id: Option<String>,

    /// Where another node is: `--peer b=http://10.0.0.2:9200`. Repeatable.
    ///
    /// Only needed for an index whose `shard_nodes` places shards elsewhere.
    /// Every node such an index names must be here, and that is checked when
    /// the index opens rather than at the first request that needs it: a
    /// placement pointing at a node nobody configured is a deployment
    /// mistake, and finding it at boot is cheaper than finding it in traffic.
    #[arg(
        long = "peer",
        value_name = "ID=URL",
        env = "WAGON_PEERS",
        value_delimiter = ','
    )]
    pub peers: Vec<String>,

    /// Credentials file: users, API keys and roles, as JSON.
    ///
    /// Without it Wagon authenticates nobody and permits everything, which is
    /// what a laptop wants and what no exposed port does. With it, every
    /// request must carry credentials that some role permits -- except the
    /// health probes, which answer either way because a probe cannot present
    /// any and a 401 there takes the pod down.
    ///
    /// Make one with `wagond hash-password` and `wagond generate-api-key`.
    #[arg(long, env = "WAGON_AUTH_FILE")]
    pub auth_file: Option<PathBuf>,

    /// Give unauthenticated requests this role. Repeatable.
    ///
    /// Only meaningful with --auth-file. The usual use is a read-only role
    /// for a dashboard that cannot hold a secret. Without it, a request with
    /// no credentials is refused.
    #[arg(
        long = "anonymous-role",
        env = "WAGON_ANONYMOUS_ROLES",
        value_delimiter = ','
    )]
    pub anonymous_roles: Vec<String>,

    /// Requests a second, per caller. 0, the default, is no limit.
    ///
    /// A caller is the authenticated user or API key, not the address: behind
    /// a load balancer every request arrives from one address, and a
    /// per-address bucket would be one bucket for everybody. With no
    /// credentials file there are no identities, and the address is used.
    #[arg(long, env = "WAGON_RATE_LIMIT_RPS", default_value_t = 0)]
    pub rate_limit_rps: u32,

    /// How many requests a caller may make at once after being idle.
    /// Defaults to one second's worth.
    #[arg(long, env = "WAGON_RATE_LIMIT_BURST")]
    pub rate_limit_burst: Option<u32>,

    /// Hits one search may return. See `wagon_core::limits` for the rest and
    /// why they default where they do.
    #[arg(long, env = "WAGON_MAX_SEARCH_SIZE", default_value_t = 10_000)]
    pub max_search_size: usize,

    /// Leaf clauses one query may hold. Lucene stops at the same number.
    #[arg(long, env = "WAGON_MAX_CLAUSES", default_value_t = 1024)]
    pub max_clauses: usize,

    /// Buckets one set of aggregations may produce.
    #[arg(long, env = "WAGON_MAX_AGG_BUCKETS", default_value_t = 65_536)]
    pub max_agg_buckets: usize,

    /// Turn off every per-request cost limit.
    ///
    /// For a single-tenant deployment that would rather have the query than
    /// the ceiling. The limits exist because the alternative to refusing an
    /// enormous request is an out-of-memory kill that takes every other
    /// request on the node with it.
    #[arg(long, env = "WAGON_NO_COST_LIMITS", default_value_t = false)]
    pub no_cost_limits: bool,

    /// PEM certificate chain to serve HTTPS with. Needs --tls-key.
    #[arg(long, env = "WAGON_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,

    /// PEM private key for --tls-cert. PKCS#8, PKCS#1 or SEC1.
    #[arg(long, env = "WAGON_TLS_KEY")]
    pub tls_key: Option<PathBuf>,

    /// PEM bundle of the certificate authorities that may issue client
    /// certificates. Turns on mTLS. Needs --tls-cert.
    ///
    /// Unset -- the default, and what every deployment that does not add
    /// this flag keeps -- means no client authentication: TLS proves the
    /// server to the client and nothing about the client to the server.
    ///
    /// Set, the TLS handshake itself refuses a client whose certificate no
    /// authority in the bundle signed, before a byte of HTTP is read. That
    /// is a connection gate, not an identity: the caller is still the user
    /// or API key in the `Authorization` header, and the roles that decide
    /// what they may do are still the ones in the credentials file. See the
    /// README on what a certificate does not yet do here.
    #[arg(long, env = "WAGON_TLS_CLIENT_CA")]
    pub tls_client_ca: Option<PathBuf>,

    /// Whether a client certificate is required, once --tls-client-ca names
    /// a bundle. Defaults to `required`.
    #[arg(long, env = "WAGON_TLS_CLIENT_AUTH", value_enum)]
    pub tls_client_auth: Option<ClientAuth>,

    /// Write an audit record for every authorization decision to this file,
    /// as JSON lines. `-` writes them to stdout instead.
    ///
    /// Off by default. One record per request, flushed as it is written, so
    /// it costs a small allocation and a write syscall on every request --
    /// measured at well under a tenth of a percent of a search, and still
    /// not something to turn on without meaning to.
    ///
    /// Its own file rather than the ordinary log, because `--log-level` and
    /// `PUT /v1/_logging` change what the ordinary log emits, at runtime,
    /// and an audit record that an authenticated caller can switch off is
    /// not evidence. Records are JSON lines whatever `--log-format` says.
    ///
    /// Needs --auth-file: with no credentials file there are no identities,
    /// and a file full of records naming nobody is not an audit trail.
    #[arg(long, env = "WAGON_AUDIT_LOG")]
    pub audit_log: Option<PathBuf>,

    /// JSON corpus to load at boot, so `docker run` gives a working demo.
    #[arg(long, env = "WAGON_SEED")]
    pub seed: Option<PathBuf>,

    /// Index a bare-array `--seed` file loads into. Not needed for a seed file
    /// that declares its own schemas, nor when exactly one index exists.
    #[arg(long, env = "WAGON_SEED_INDEX")]
    pub seed_index: Option<String>,

    /// Deadline applied to a search that does not set `timeout_ms`.
    #[arg(long, env = "WAGON_SEARCH_TIMEOUT_MS", default_value_t = 5_000)]
    pub search_timeout_ms: u64,

    /// Seconds to keep serving after SIGTERM before the listener closes, so
    /// load balancers notice `/readyz` has gone red first.
    #[arg(long, env = "WAGON_SHUTDOWN_GRACE_MS", default_value_t = 0)]
    pub shutdown_grace_ms: u64,

    /// Serve the web dashboard at `/`. The API is unaffected either way: it
    /// stays under `/v1`, `/healthz`, `/readyz`, `/metrics`.
    ///
    /// Read by `wagon_api::DashboardConfig::from_process`, which resolves this
    /// flag and `--dashboard-dir` from the command line and the environment.
    /// Declared here so `wagond --help` documents them and clap validates them.
    #[arg(
        long,
        env = "WAGON_DASHBOARD",
        default_value_t = true,
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set
    )]
    pub dashboard: bool,

    /// Directory holding the dashboard's static assets. A missing directory is
    /// not fatal: the server explains itself at `/` and keeps serving the API.
    #[arg(long, env = "WAGON_DASHBOARD_DIR", default_value = "./dashboard")]
    pub dashboard_dir: PathBuf,
}

impl Config {
    /// Reject a configuration that cannot mean what it says, before anything
    /// is opened.
    /// This node's name, for the leadership tiebreak.
    ///
    /// The hostname when nothing was given: in a StatefulSet that is the pod
    /// name, which differs between replicas and survives a restart. The
    /// fallback is a constant rather than something random, because a name
    /// that changes on every restart would make a node unable to recognise
    /// its own previous leadership.
    pub fn node_id(&self) -> String {
        if let Some(id) = &self.node_id {
            if !id.trim().is_empty() {
                return id.clone();
            }
        }
        std::env::var("HOSTNAME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| "wagon".to_string())
    }

    /// `--peer id=url` pairs, as a map.
    pub fn peer_map(&self) -> Result<std::collections::BTreeMap<String, String>, String> {
        let mut map = std::collections::BTreeMap::new();
        for peer in &self.peers {
            let Some((id, url)) = peer.split_once('=') else {
                return Err(format!(
                    "--peer {peer:?} is not `id=url`, for example \
                     --peer b=http://10.0.0.2:9200"
                ));
            };
            let (id, url) = (id.trim(), url.trim());
            if id.is_empty() || url.is_empty() {
                return Err(format!("--peer {peer:?} has an empty id or url"));
            }
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(format!(
                    "--peer {peer:?}: the url must start with http:// or https://"
                ));
            }
            if let Some(existing) =
                map.insert(id.to_string(), url.trim_end_matches('/').to_string())
            {
                return Err(format!(
                    "--peer names `{id}` twice, as {existing:?} and {url:?}"
                ));
            }
        }
        Ok(map)
    }

    pub fn check(&self) -> Result<(), String> {
        let peers = self.peer_map()?;
        if self.node_id().is_empty() {
            return Err("--node-id must not be empty".to_string());
        }
        // A peer entry naming this node is always a mistake, and a quiet one.
        // Nothing downstream filters the local node out of a fan-out: an
        // index create is sent to every peer the placement names, so a node
        // that lists itself under its own id sends its own writes to whatever
        // URL that entry points at. If the URL is this node, the request
        // arrives marked as already forwarded and is dropped; if it is
        // another machine, that machine quietly becomes the home of shards
        // this node believes it owns. Neither is visible until a read comes
        // back empty.
        if let Some(url) = peers.get(&self.node_id()) {
            return Err(format!(
                "--peer names this node's own id `{}` at {url:?}. A peer list is the \
                 other nodes; this node is not a peer of itself. Nothing filters the \
                 local node out of a fan-out, so this would send writes this node \
                 owns to {url:?} as well. Drop the entry, or give this node a \
                 different --node-id",
                self.node_id()
            ));
        }
        if self.follower && self.kafka_brokers.is_none() {
            return Err(
                "--follower needs --kafka-brokers: a follower applies what it finds in \
                 the shared log, and a log on this machine's disk is not one. Without \
                 brokers this node would refuse every write and never receive any, \
                 which is a server that does nothing"
                    .to_string(),
            );
        }
        if let Some(brokers) = &self.kafka_brokers {
            if brokers.iter().all(|b| b.trim().is_empty()) {
                return Err("--kafka-brokers was given but is empty".to_string());
            }
        }
        if self.kafka_topic_prefix.trim().is_empty() {
            return Err("--kafka-topic-prefix must not be empty".to_string());
        }
        if !self.anonymous_roles.is_empty() && self.auth_file.is_none() {
            return Err(
                "--anonymous-role needs --auth-file: without a credentials file there \
                 are no roles to name, and every request is already permitted \
                 everything. Naming a role here would read as a restriction and \
                 impose none"
                    .to_string(),
            );
        }
        if let Some(socket) = &self.socket_addr {
            // Two listeners on one address is a bind failure a few seconds
            // later, after recovery has already run. Saying so now costs
            // nothing and saves reading a `kind: AddrInUse` out of a log.
            // Port 0 is exempt: it means "whatever is free", so two
            // listeners asking for it get two different ports. Tests ask for
            // it on both, and refusing that would be refusing a
            // configuration that works.
            if socket.trim() == self.addr.trim() && !socket.trim().ends_with(":0") {
                return Err(format!(
                    "--socket-addr and --addr are both {socket:?}: the socket transport \
                     is a second listener on a port of its own, not a second protocol \
                     on the HTTP port"
                ));
            }
            if socket.trim().is_empty() {
                return Err("--socket-addr was given but is empty".to_string());
            }
            if self.socket_max_frame_bytes < 1024 {
                return Err(format!(
                    "--socket-max-frame-bytes is {}: a limit below a kilobyte refuses \
                     every request with a body, which is every write and most searches",
                    self.socket_max_frame_bytes
                ));
            }
        }
        match (&self.tls_cert, &self.tls_key) {
            (Some(_), None) => {
                return Err("--tls-cert needs --tls-key".to_string());
            }
            (None, Some(_)) => {
                return Err("--tls-key needs --tls-cert".to_string());
            }
            _ => {}
        }
        if self.tls_client_ca.is_some() && self.tls_cert.is_none() {
            return Err(
                "--tls-client-ca needs --tls-cert: client certificates are checked \
                 during the TLS handshake, and without --tls-cert this node serves \
                 plain HTTP and there is no handshake to check them in"
                    .to_string(),
            );
        }
        if self.tls_client_auth.is_some() && self.tls_client_ca.is_none() {
            return Err(
                "--tls-client-auth needs --tls-client-ca: with no bundle of issuing \
                 authorities there is nothing to verify a client certificate against, \
                 and `required` would refuse every connection"
                    .to_string(),
            );
        }
        if self.audit_log.is_some() && self.auth_file.is_none() {
            return Err(
                "--audit-log needs --auth-file: with no credentials file every request \
                 is already permitted everything and no request has an identity, so \
                 the audit log would record a stream of decisions naming nobody. That \
                 reads as an audit trail and is not one"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// What the socket listener is allowed to hold. The per-connection
    /// in-flight limit is not a flag: see
    /// `wagon_api::socket::MAX_INFLIGHT_PER_CONNECTION` for why.
    pub fn socket_options(&self) -> wagon_api::SocketOptions {
        wagon_api::SocketOptions {
            max_connections: self.socket_max_connections.max(1),
            max_frame_bytes: self.socket_max_frame_bytes,
            ..wagon_api::SocketOptions::default()
        }
    }

    /// What one request may cost.
    pub fn limits(&self) -> wagon_core::limits::Limits {
        if self.no_cost_limits {
            return wagon_core::limits::Limits::unlimited();
        }
        wagon_core::limits::Limits {
            max_size: self.max_search_size,
            max_from: self.max_search_size,
            max_clauses: self.max_clauses,
            max_agg_buckets: self.max_agg_buckets,
            ..Default::default()
        }
    }

    /// A config suitable for tests: ephemeral port, no snapshots on a timer.
    pub fn for_test(data_dir: PathBuf) -> Self {
        Config {
            data_dir,
            addr: "127.0.0.1:0".to_string(),
            socket_addr: None,
            socket_max_connections: 1024,
            socket_max_frame_bytes: wagon_api::socket::wire::DEFAULT_MAX_FRAME_BYTES,
            commit_interval_ms: 50,
            snapshot_interval_s: 0,
            wal_sync: WalSync::Never,
            index_sync: IndexSync::EveryCommit,
            wal_segment_bytes: wagon_ingest::DEFAULT_SEGMENT_MAX_BYTES,
            log_format: LogFormat::Text,
            log_level: "warn".to_string(),
            engine: EngineKind::Tantivy,
            snapshot_retain: 3,
            replication_repo: None,
            publish_interval_s: 30,
            poll_interval_s: 15,
            search_threads: 1,
            writer_threads: 2,
            writer_heap_mb: 0,
            // Unbounded: hold every record, as before.
            doc_cache_entries: 0,
            doc_cache_bytes: 0,
            write_streams: 1,
            cursor_secret: Some("wagon-test-cursor-secret".to_string()),
            kafka_brokers: None,
            kafka_topic_prefix: "wagon".to_string(),
            follower: false,
            node_id: None,
            auth_file: None,
            anonymous_roles: Vec::new(),
            rate_limit_rps: 0,
            rate_limit_burst: None,
            max_search_size: 10_000,
            max_clauses: 1024,
            max_agg_buckets: 65_536,
            no_cost_limits: false,
            tls_cert: None,
            tls_key: None,
            tls_client_ca: None,
            tls_client_auth: None,
            audit_log: None,
            peers: Vec::new(),
            seed: None,
            seed_index: None,
            search_timeout_ms: 5_000,
            shutdown_grace_ms: 0,
            dashboard: true,
            dashboard_dir: PathBuf::from("./dashboard"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn flags_are_well_formed() {
        Config::command().debug_assert();
    }

    #[test]
    fn a_node_cannot_be_its_own_peer() {
        // The failure this prevents is silent: nothing filters the local node
        // out of an index-create fan-out, so a node listing itself sends its
        // own shards somewhere else and only an empty read reveals it.
        let c = Config::parse_from([
            "wagond",
            "--node-id",
            "a",
            "--peer",
            "a=http://elsewhere:8080",
        ]);
        let err = c.check().expect_err("a self-peer must be refused");
        assert!(err.contains("own id `a`"), "unhelpful message: {err}");

        // Other nodes under other ids are the normal case and stay allowed.
        let c = Config::parse_from([
            "wagond",
            "--node-id",
            "a",
            "--peer",
            "b=http://b:8080",
            "--peer",
            "c=http://c:8080",
        ]);
        c.check().expect("peers that are not this node are fine");
    }

    #[test]
    fn client_certificates_are_off_unless_a_bundle_is_named() {
        // The default this must never change: no flag, no client auth.
        let c = Config::parse_from(["wagond"]);
        assert!(c.tls_client_ca.is_none());
        assert!(c.tls_client_auth.is_none());
        c.check().unwrap();
    }

    #[test]
    fn a_client_ca_without_a_server_certificate_is_refused() {
        // There is no handshake to check a client certificate in.
        let c = Config::parse_from(["wagond", "--tls-client-ca", "/tmp/ca.pem"]);
        let e = c.check().expect_err("mTLS over plain HTTP means nothing");
        assert!(e.contains("--tls-client-ca needs --tls-cert"), "{e}");
    }

    #[test]
    fn a_client_auth_mode_without_a_bundle_is_refused() {
        let c = Config::parse_from([
            "wagond",
            "--tls-cert",
            "/tmp/c.pem",
            "--tls-key",
            "/tmp/k.pem",
            "--tls-client-auth",
            "required",
        ]);
        let e = c.check().expect_err("there is nothing to verify against");
        assert!(e.contains("--tls-client-auth needs --tls-client-ca"), "{e}");
    }

    #[test]
    fn a_full_mtls_configuration_is_accepted() {
        let c = Config::parse_from([
            "wagond",
            "--tls-cert",
            "/tmp/c.pem",
            "--tls-key",
            "/tmp/k.pem",
            "--tls-client-ca",
            "/tmp/ca.pem",
            "--tls-client-auth",
            "optional",
        ]);
        c.check().unwrap();
        assert_eq!(c.tls_client_auth, Some(ClientAuth::Optional));
    }

    #[test]
    fn an_audit_log_needs_a_credentials_file() {
        let c = Config::parse_from(["wagond", "--audit-log", "/tmp/audit.jsonl"]);
        let e = c.check().expect_err("there would be nobody to name");
        assert!(e.contains("--audit-log needs --auth-file"), "{e}");

        let c = Config::parse_from([
            "wagond",
            "--audit-log",
            "/tmp/audit.jsonl",
            "--auth-file",
            "/tmp/creds.json",
        ]);
        c.check().unwrap();
    }

    #[test]
    fn a_lone_dash_means_stdout_and_clap_does_not_read_it_as_a_flag() {
        let c = Config::parse_from([
            "wagond",
            "--audit-log",
            "-",
            "--auth-file",
            "/tmp/creds.json",
        ]);
        assert_eq!(c.audit_log, Some(PathBuf::from("-")));
        c.check().unwrap();
    }

    #[test]
    fn defaults_match_the_spec() {
        let c = Config::parse_from(["wagond"]);
        assert_eq!(c.addr, "0.0.0.0:8080");
        assert!(c.audit_log.is_none());
        assert_eq!(c.commit_interval_ms, 1000);
        assert_eq!(c.wal_sync, WalSync::Interval);
        assert_eq!(c.engine, EngineKind::Tantivy);
        assert!(c.dashboard);
        assert_eq!(c.dashboard_dir, PathBuf::from("./dashboard"));
    }

    #[test]
    fn the_dashboard_can_be_switched_off() {
        let c = Config::parse_from(["wagond", "--dashboard=false"]);
        assert!(!c.dashboard);
        let c = Config::parse_from(["wagond", "--dashboard", "false"]);
        assert!(!c.dashboard);
        let c = Config::parse_from(["wagond", "--dashboard-dir", "/srv/ui"]);
        assert_eq!(c.dashboard_dir, PathBuf::from("/srv/ui"));
    }

    #[test]
    fn flags_override_defaults() {
        let c = Config::parse_from([
            "wagond",
            "--addr",
            "127.0.0.1:9",
            "--wal-sync",
            "always",
            "--log-format",
            "json",
        ]);
        assert_eq!(c.addr, "127.0.0.1:9");
        assert_eq!(c.wal_sync, WalSync::Always);
        assert_eq!(c.log_format, LogFormat::Json);
    }

    #[test]
    fn a_follower_without_brokers_is_refused() {
        // Otherwise this node refuses every write and never receives any: a
        // server that answers searches about nothing, forever, without
        // complaining once.
        let mut cfg = Config::for_test(PathBuf::from("/tmp/x"));
        cfg.follower = true;
        cfg.kafka_brokers = None;
        let err = cfg.check().unwrap_err();
        assert!(err.contains("--kafka-brokers"), "{err}");
    }

    #[test]
    fn a_follower_with_brokers_is_fine() {
        let mut cfg = Config::for_test(PathBuf::from("/tmp/x"));
        cfg.follower = true;
        cfg.kafka_brokers = Some(vec!["localhost:9092".into()]);
        assert!(cfg.check().is_ok());
    }

    #[test]
    fn empty_broker_lists_and_prefixes_are_refused() {
        let mut cfg = Config::for_test(PathBuf::from("/tmp/x"));
        cfg.kafka_brokers = Some(vec!["".into(), "  ".into()]);
        assert!(cfg.check().is_err());

        let mut cfg = Config::for_test(PathBuf::from("/tmp/x"));
        cfg.kafka_topic_prefix = "  ".into();
        assert!(cfg.check().is_err());
    }

    #[test]
    fn the_socket_transport_is_off_unless_asked_for() {
        // The whole promise of the feature: a deployment that says nothing
        // about it gets the server it had before.
        let c = Config::parse_from(["wagond"]);
        assert_eq!(c.socket_addr, None);
        let c = Config::parse_from(["wagond", "--socket-addr", "0.0.0.0:8081"]);
        assert_eq!(c.socket_addr.as_deref(), Some("0.0.0.0:8081"));
        assert_eq!(c.socket_max_connections, 1024);
        assert_eq!(c.socket_options().max_connections, 1024);
    }

    #[test]
    fn the_socket_and_http_listeners_may_not_share_an_address() {
        let mut cfg = Config::for_test(PathBuf::from("/tmp/x"));
        cfg.addr = "127.0.0.1:8080".into();
        cfg.socket_addr = Some("127.0.0.1:8080".into());
        let err = cfg.check().unwrap_err();
        assert!(err.contains("second listener"), "{err}");
    }

    #[test]
    fn a_frame_limit_that_refuses_every_write_is_refused() {
        let mut cfg = Config::for_test(PathBuf::from("/tmp/x"));
        cfg.socket_addr = Some("127.0.0.1:0".into());
        cfg.socket_max_frame_bytes = 16;
        assert!(cfg.check().is_err());
        // The same silly number with the transport off is nobody's problem.
        cfg.socket_addr = None;
        assert!(cfg.check().is_ok());
    }

    #[test]
    fn a_standalone_default_passes() {
        assert!(Config::for_test(PathBuf::from("/tmp/x")).check().is_ok());
    }
}
