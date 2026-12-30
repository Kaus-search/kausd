//! `TantivyEngine`: [`Engine`] over the real crates.
//!
//! This is the production implementation of the same trait [`MemEngine`] models.
//! Nothing in `routes/` changes between the two; `wagond --engine tantivy|mem`
//! picks one.
//!
//! # One index, five pieces
//!
//! Each index owns a complete, independent stack:
//!
//! | piece | crate | what it holds |
//! |---|---|---|
//! | `WagonIndex` | `wagon-index` | the Tantivy index, its single writer, the reader swap |
//! | `MemCounterStore` | `wagon-counters` | the in-place counter columns |
//! | `MemDocStore` | `wagon-docstore` | versioned records, immediately consistent |
//! | `Wal` + `Writer` | `wagon-ingest` | the ordered log and the one writer applying it |
//! | `LocalSnapshotter` | `wagon-snapshot` | all three stores frozen together, plus the log offset |
//!
//! One WAL per index, so an index's log offsets are its own and deleting an
//! index takes its log with it. `Checkpoint::offsets` is keyed `"wal"` per index,
//! which is the key `wagon-snapshot` and `wagon-ingest` agree on.
//!
//! # Boot order
//!
//! [`TantivyEngine::open`] does, per index and in this order: restore the newest
//! snapshot over the live store directories (**before** any store object exists,
//! because a restore replaces files), construct the three stores from those
//! files, open the WAL, build the writer at the snapshot's offset, then replay
//! the log tail. Only when every index has been through that does the caller
//! flip [`TantivyEngine::set_ready`], which is what `/readyz` reports.
//!
//! # One reader, one counter snapshot, per request
//!
//! [`Engine::search`] takes exactly one `IndexReader` and one `CounterSnapshot`
//! and threads both through query compilation and collection, so a response can
//! never be assembled from two different views of the index.

pub mod follower;
mod scroll;
mod sink;

use crate::engine::{
    AnalyzeRequest, AnalyzeResponse, AnalyzeToken, CopyAt, Created, Engine, ExplainRequest,
    ExplainResponse, Feed, IndexInfo, IndexStats, Lineage, LocalSearch, SnapshotCoverage,
    StagedCopy, StoredDoc, WriteAck,
};
use crate::object_replication::Following;
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tantivy::collector::Count;
use tantivy::tokenizer::TokenizerManager;
use wagon_collect::{CursorKey, SearchCtx};
use wagon_core::event::Checkpoint;
use wagon_core::query::Query;
use wagon_core::search::{Hit, SearchRequest, SearchResponse};
use wagon_core::stats::ClusterStats;
use wagon_core::store::{CounterStore, CounterView, DocStore};
use wagon_core::suggest::{Candidates, TermSuggest};
use wagon_core::{
    version, DocId, Epoch, FieldType, IndexSchema, LogOffset, Result, Value, WagonError,
    WriteEvent, WriteOp,
};
use wagon_counters::MemCounterStore;
use wagon_docstore::MemDocStore;
use wagon_index::{IndexOptions, WagonIndex};
use wagon_ingest::kafka::KafkaSource;
use wagon_ingest::write_log::WriteLog;
use wagon_ingest::{ApplyOutcome, SyncPolicy, Wal, WalConfig, WalSource, Writer, WriterConfig};
use wagon_query::{Counters, QueryCtx};
use wagon_schema::SchemaRegistry;
use wagon_snapshot::{
    LiveDirs, LocalDirStore, LocalSnapshotter, SnapshotScheduler, SnapshotStore, SnapshotStores,
    SCHEMA_FILE,
};

pub use sink::EngineSink;

/// Checkpoint key for an index's own write-ahead log.
const WAL_SOURCE: &str = "wal";
/// Checkpoint key for a log on a broker.
///
/// Different from `WAL_SOURCE` on purpose. A node that was switched between
/// modes must not resume a Kafka offset against a WAL, or the reverse: the two
/// offset spaces have nothing to do with each other, and applying one to the
/// other would skip or repeat an arbitrary stretch of history. An unrecognised
/// key reads as "no checkpoint", which replays from the beginning -- slow, and
/// correct.
const KAFKA_SOURCE: &str = "kafka";

/// Settings for replication through object storage.
#[derive(Debug, Clone)]
pub struct ObjectReplication {
    /// A repository registered with `PUT /v1/_snapshot/{repo}`. The same
    /// one every node in the cluster names: a follower reading a different
    /// bucket from the one the leader writes is a follower that is simply
    /// empty, and nothing would say so.
    pub repo: String,
    /// How often a leader publishes a shard whose offset has moved.
    pub publish_every: std::time::Duration,
    /// How often a follower looks for a generation it does not have.
    pub poll_every: std::time::Duration,
}

/// Knobs that are not part of an index schema.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub data_dir: PathBuf,
    /// Replicate through a bucket rather than node to node. See
    /// [`crate::object_replication`] for what that trades away.
    pub object_replication: Option<ObjectReplication>,
    /// When an append is handed to the OS and when it is fsynced.
    pub wal_sync: SyncPolicy,
    /// Whether an index commit is also a device flush.
    ///
    /// A commit is how a document becomes searchable, so it happens once per
    /// shard per `commit_interval_ms`; Tantivy's commit is also durable, so at
    /// sixteen shards that is sixteen fsyncs a second buying a guarantee the
    /// write-ahead log has already bought. [`wagon_index::Durability::OnDemand`]
    /// separates the two, and is safe to turn on because nothing in Wagon
    /// recovers from the live index directory — a boot restores the newest
    /// snapshot over it, and with no snapshot the writer replays the log from
    /// offset zero.
    ///
    /// The default is nonetheless `EveryCommit`, and the reason is a
    /// measurement rather than a worry about correctness: the win is +25.9%
    /// at sixteen shards on macOS, where an fsync is `F_FULLFSYNC`, and the
    /// shard-count penalty it removes is between -2.7% and -5.7% on a Linux
    /// Xeon against -27.4% on that laptop. Changing how a server reaches the
    /// disk by default wants a number from the platform servers run on. See
    /// `docs/throughput.md`.
    ///
    /// A shard this node *follows* ignores this and always commits durably:
    /// its directory is the only record of its contents, because its events
    /// are in another node's log.
    pub index_durability: wagon_index::Durability,
    /// Size at which the log rolls to a new segment, and so the granularity at
    /// which a checkpoint can give log space back.
    pub wal_segment_bytes: u64,
    /// Most document-store records to keep resident per shard, or `None` to
    /// keep every one of them -- the default, and what every deployment did
    /// before this existed.
    ///
    /// Set, the document store becomes a bounded cache over the index: a
    /// record evicted from it is rebuilt from the index on the next read,
    /// body and version both. That bounds resident memory, which otherwise
    /// grows with document count whatever the index size. It also makes
    /// `persist` refuse, because a snapshot of a cache is a file that looks
    /// complete and is not. See `docs/memory.md` for the measurements and
    /// for what the cap costs.
    ///
    /// Not worth setting below a few tens of millions of documents.
    pub doc_cache_entries: Option<usize>,
    pub doc_cache_bytes: Option<u64>,
    /// Tantivy writer heap, per index.
    pub writer_heap_bytes: usize,
    /// Tantivy indexing threads per index. See `wagon_index::DEFAULT_WRITER_THREADS`.
    pub writer_threads: usize,
    /// Where the other nodes are: node id to base URL, such as
    /// `http://10.0.0.2:9200`. Only the nodes this one has to reach need to
    /// be here, but a missing one is an error at open time rather than at the
    /// first request that needs it.
    pub peers: BTreeMap<String, String>,
    /// Write streams per index.
    ///
    /// One stream is one log, one writer and one apply gate. A write is routed
    /// to a stream by its document id, so a document always takes the same one
    /// and its own history stays strictly ordered; streams run independently of
    /// each other. They all feed a single Tantivy index, so searching, scoring
    /// and aggregation are unaffected -- what changes is only how many writes
    /// can be in flight at once.
    ///
    /// `1` is the historical behaviour, byte for byte on disk. Above that, each
    /// stream keeps its own WAL directory, so the number cannot be changed on
    /// an existing index without a reindex; [`TantivyEngine::open`] refuses
    /// rather than read a layout that does not match.
    pub write_streams: usize,
    /// How often each index snapshots. `None` disables the scheduler — which
    /// also means the WAL is never released, because `wagon-ingest` only retires
    /// log at the last *published snapshot's* offset, not at the last commit.
    pub snapshot_interval: Option<Duration>,
    /// Snapshots kept per index.
    pub snapshot_retain: usize,
    /// Secret cursors are signed with. Replicas serving the same index must
    /// share one, or a cursor issued by one is rejected by another. `None`
    /// generates a process-local key, which is correct for a single node and
    /// wrong for a replica set.
    pub cursor_secret: Option<String>,
    /// Threads one search may spread its segments across. `1` is Tantivy's
    /// single-threaded searcher; see [`wagon_index::IndexOptions::search_threads`]
    /// for why that is the default.
    pub search_threads: usize,
    /// Brokers to put the write log on. `None` keeps the log on this machine,
    /// which is standalone mode and cannot be replicated: a second node would
    /// have no way to see the first one's writes.
    pub kafka_brokers: Option<Vec<String>>,
    /// Prefix for the per-index topic. Each index keeps its own log, as it
    /// keeps its own WAL, so offsets and checkpoints stay per index.
    pub kafka_topic_prefix: String,
    /// Whether this node may accept writes.
    ///
    /// A replica follows the log and serves reads. It is not a degraded
    /// leader: the distinction is that it never appends, so there is exactly
    /// one writer per index however many nodes are running.
    pub role: Role,
    /// Which leadership this node writes under.
    ///
    /// Set when a node is promoted, left unclaimed otherwise. Every event it
    /// appends carries it, and every node that reads the log compares it with
    /// the newest it has seen -- which is how a deposed leader's writes are
    /// discarded without the two nodes ever speaking to each other.
    pub epoch: Epoch,
    /// This node's name. Two jobs, and they want the same answer: breaking a
    /// tie between two promotions against the same log offset, and saying
    /// which of a distributed index's shards this node holds -- it holds the
    /// ones whose entry in `shard_nodes` is this string. Must differ between
    /// nodes; a hostname does.
    pub node_id: String,
}

/// Whether a node writes to the log or only follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Role {
    /// Accepts writes, appends them, applies them.
    #[default]
    Leader,
    /// Serves reads, follows the log, refuses writes.
    Follower,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions {
            data_dir: PathBuf::from("./data"),
            object_replication: None,
            wal_sync: SyncPolicy::Interval(Duration::from_millis(200)),
            index_durability: wagon_index::Durability::EveryCommit,
            wal_segment_bytes: wagon_ingest::DEFAULT_SEGMENT_MAX_BYTES,
            // Unbounded: today's behaviour, unchanged.
            doc_cache_entries: None,
            doc_cache_bytes: None,
            writer_heap_bytes: wagon_index::DEFAULT_WRITER_HEAP_BYTES,
            peers: BTreeMap::new(),
            writer_threads: wagon_index::DEFAULT_WRITER_THREADS,
            write_streams: 1,
            snapshot_interval: Some(Duration::from_secs(300)),
            snapshot_retain: 3,
            cursor_secret: None,
            search_threads: 1,
            kafka_brokers: None,
            kafka_topic_prefix: "wagon".to_string(),
            role: Role::Leader,
            epoch: Epoch::none(),
            node_id: "wagon".to_string(),
        }
    }
}

/// What recovery did, for logging and for the smoke tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovered {
    pub indices: usize,
    pub snapshots_restored: usize,
    pub replayed: usize,
    /// Index directories thrown away because a previous run left them
    /// unsynced. Non-zero after any unclean stop of a node whose indices
    /// commit [`wagon_index::Durability::OnDemand`], which is the default:
    /// it says the contents were rebuilt from the snapshot and the log, not
    /// that anything was lost.
    pub discarded_unsynced: usize,
}

/// Where a rebuilt index is written before it is taken into a snapshot.
///
/// A dot keeps these out of the way of a real index name, which the schema
/// registry does not allow a dot in.
const REBUILD_SUFFIX: &str = ".rebuilding";

/// What the directory of a deleted index is called while it is being removed.
const DELETED_SUFFIX: &str = ".deleted";

/// Where the index being replaced waited while fields were added to it, up to
/// 1.7. Nothing writes one now; see [`settle_directories`].
const RETIRED_SUFFIX: &str = ".retired";

/// How long a request waits for an index that is being closed and opened
/// again, or rebuilt, before it is told to come back.
const REOPEN_WAIT: Duration = Duration::from_secs(30);

/// Finish what a crash interrupted, before any index is opened.
fn settle_directories(indices: &Path, schemas: &SchemaRegistry) -> Result<()> {
    if !indices.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(indices)? {
        let dir = entry?.path();
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(index) = name.strip_suffix(DELETED_SUFFIX) {
            // The rename that gave it this name was the delete. An index made
            // since under the same name has a directory of its own.
            if !indices.join(index).is_dir() && schemas.try_get(index).is_some() {
                schemas.delete(index)?;
            }
            tracing::info!(index, "finishing a delete that was interrupted");
            wagon_core::fsutil::remove_dir_all(&dir)?;
        } else if name.ends_with(REBUILD_SUFFIX) {
            wagon_core::fsutil::remove_dir_all(&dir)?;
        } else if let Some(index) = name.strip_suffix(RETIRED_SUFFIX) {
            let live = indices.join(index);
            if live.exists() {
                tracing::warn!(
                    dir = %dir.display(),
                    "left by an earlier version that stopped while adding fields; it is a \
                     copy from before that and can be removed"
                );
            } else {
                tracing::warn!(index, "putting back an index that was being replaced");
                std::fs::rename(&dir, &live)?;
                wagon_core::fsutil::sync_dir(indices);
            }
        }
    }
    Ok(())
}

/// One index and everything that writes to or reads from it.
/// One write stream: a log, the writer that applies it, and the lock that
/// makes appending and applying a single step.
///
/// An index may have several. They are independent of each other -- separate
/// logs, separate offsets, separate gates -- but they all feed one Tantivy
/// index and one document store, so nothing on the read side knows they exist.
/// One write-ahead log, and the lock that orders appends to it.
///
/// There is one of these per write stream per *index*, and every shard of
/// that index shares it. A shard used to own its log, which meant a bulk
/// request split sixteen ways ended in sixteen fsyncs where an unsharded
/// index paid one, and cost about four fifths of the write throughput. The
/// shards' writers stay separate; only the log is shared.
struct SharedLog {
    log: WriteLog,
    /// Held only to release WAL segments once a snapshot has been published.
    ///
    /// `None` when the log is on a broker: retention is the broker's business
    /// there, and dropping records because this node has applied them would be
    /// wrong while another replica is still behind.
    release: Option<Mutex<WalSource>>,
    /// SPEC non-negotiable 4, read per stream: one writer per stream.
    /// `Writer::apply` refuses an out-of-order offset, so appending and
    /// applying are one critical section rather than two. With shards sharing
    /// the log this also orders them against each other, which is what makes
    /// one offset sequence meaningful across all of them.
    write_lock: Mutex<()>,
    source_name: String,
    held: SharedHeld,
}

/// What other nodes still need of a log, which is kept for them.
///
/// It belongs to the engine and not to the open log. Adding a field closes the
/// index and opens it again, on a new snapshot that covers all of the log, and
/// without this everything the copies were still to be sent would go.
#[derive(Default)]
struct Held {
    /// Whole copies being sent, by token, and where the log goes on from each.
    staged: HashMap<String, LogOffset>,
    /// The offset each node with a copy wants next, by its address. `None` for
    /// one that does not answer: the log is not kept for it, or a node that is
    /// gone would fill this one's disk.
    copies: HashMap<String, Option<LogOffset>>,
}

type SharedHeld = Arc<parking_lot::Mutex<Held>>;

impl Held {
    /// The first offset any of `copies` or a copy being sent still needs.
    ///
    /// The beginning, while one of them has not been heard from. It may be up
    /// and a little behind, and it is asked within seconds.
    fn first_needed(&self, copies: &[String]) -> Option<LogOffset> {
        let copies = copies
            .iter()
            .filter_map(|url| self.copies.get(url).copied().unwrap_or(Some(0)));
        copies.chain(self.staged.values().copied()).min()
    }
}

struct Stream {
    /// Shared with every other shard of this index.
    shared: Arc<SharedLog>,
    /// This shard's own. A record belonging to another shard advances this
    /// writer's fence without being applied, which is what `Writer` already
    /// does for an event naming another index.
    writer: Arc<Writer>,
}

struct IndexCtx {
    name: String,
    /// This shard's directory. Kept because a generation fetched from a
    /// bucket has to land beside the snapshots a restore reads, and the
    /// snapshotter does not say where that is.
    dir: PathBuf,
    schema: Arc<IndexSchema>,
    index: Arc<WagonIndex>,
    counters: Arc<MemCounterStore>,
    docs: Arc<MemDocStore>,
    /// At least one. A write is routed to one of these by its document id.
    streams: Vec<Stream>,
    snapshotter: Arc<LocalSnapshotter>,
    /// Present only while this node follows, one per stream. Dropping them
    /// stops the threads, which is how a promotion stops following: there is
    /// no "please stop" flag to get out of step with the threads' actual state.
    follower: Mutex<Vec<follower::Follower>>,
    scheduler: Mutex<Option<SnapshotScheduler>>,
    /// `None` for a shard made before this was recorded.
    lineage: parking_lot::Mutex<Option<Lineage>>,
}

impl IndexCtx {
    /// Whether this shard is a copy another node pushes its writes to.
    fn follows_peer(&self) -> bool {
        self.streams
            .iter()
            .any(|s| s.writer.source_name().starts_with(PEER_SOURCE_PREFIX))
    }

    /// Whether this shard is read out of a bucket rather than written here.
    fn follows_object(&self) -> bool {
        self.streams
            .iter()
            .any(|s| s.writer.source_name().starts_with(OBJECT_SOURCE_PREFIX))
    }

    /// Whether this node leads this shard. Everything that asks "may I write
    /// here" and "does this shard's fence advance from the local log" wants
    /// this one, not either of the two above: a follower is a follower
    /// whichever way its contents arrive.
    fn follows_anyone(&self) -> bool {
        self.follows_peer() || self.follows_object()
    }

    /// Snapshot this shard as it stands, resuming after everything this node's
    /// own logs hold.
    ///
    /// Whatever those logs say about the shard is from an earlier time this
    /// node led it, and is older than what the shard holds now.
    ///
    /// Never before the point the shard's last leader had reached, either: a
    /// bucket is ordered by offset, and a new leader that counted from a lower
    /// one would publish generations that every reader takes for old ones.
    fn snapshot_for_a_new_leader(&self) -> Result<()> {
        use wagon_core::store::Snapshotter as _;
        let mut resume = Checkpoint::default();
        let restored = self.snapshotter.last_checkpoint();
        for stream in &self.streams {
            let WriteLog::Local(wal) = &stream.shared.log else {
                continue;
            };
            let name = &stream.shared.source_name;
            let mut at = wal.next_offset();
            if self.follows_object() {
                at = at.max(wagon_snapshot::resume_offset(restored.as_ref(), name));
            }
            resume.offsets.insert(name.clone(), at);
        }
        self.know_every_document()?;
        self.snapshotter.snapshot(&resume)?;
        self.begin_lineage(false)?;
        wagon_core::fsutil::remove_file(&self.dir.join(COPY_FILE))
    }

    /// Save what a copy was sent since its last snapshot.
    ///
    /// Opening a shard again replays this node's log, and a copy's contents
    /// are not in it. Its leader would send them again, but the reason for
    /// opening it again may be that its leader is gone, and then this is the
    /// only place that still has writes a client was told are safe.
    fn keep_across_a_reopen(&self) -> Result<()> {
        use wagon_core::store::Snapshotter as _;
        if self.follows_peer() {
            self.snapshotter.snapshot(&Checkpoint::default())?;
        }
        Ok(())
    }

    /// Start a new history for this shard. See [`Lineage`].
    fn begin_lineage(&self, whole: bool) -> Result<()> {
        self.set_lineage(Some(&Lineage {
            id: uuid::Uuid::new_v4().to_string(),
            whole,
        }))
    }

    fn set_lineage(&self, lineage: Option<&Lineage>) -> Result<()> {
        let mut named = self.lineage.lock();
        self.write_lineage(lineage)?;
        *named = lineage.cloned();
        Ok(())
    }

    /// Only while holding `lineage`: two at once would write the same
    /// temporary file, and one would find it gone.
    fn write_lineage(&self, lineage: Option<&Lineage>) -> Result<()> {
        let path = self.dir.join(LINEAGE_FILE);
        match lineage {
            Some(l) => wagon_core::fsutil::atomic_write(&path, &serde_json::to_vec(l)?),
            None => wagon_core::fsutil::remove_file(&path),
        }
    }

    /// Give the document store what only the index holds.
    ///
    /// A copy that restarts before its first snapshot has its index and an
    /// empty store. While it is a copy that is harmless, because it takes
    /// nothing on the store's word. A leader does: a document missing from
    /// the store is new, and writing it again would leave two of it.
    fn know_every_document(&self) -> Result<()> {
        let writers: Vec<_> = self.streams.iter().map(|s| s.writer.clone()).collect();
        Writer::commit_group_now(&writers)?;
        let reader = self.index.reader();
        if self.docs.is_bounded() || self.docs.len() as u64 >= reader.num_docs() {
            return Ok(());
        }
        for address in reader.addresses() {
            let (doc, version, source) = reader.rebuildable_at(address)?;
            if !self.docs.contains(&doc.id) {
                let body = sink::body_of(&doc, source)?;
                self.docs.hydrate(&doc.id, version.unwrap_or(1), body)?;
            }
        }
        Ok(())
    }
}

/// Says which history a shard's contents belong to. See [`Lineage`].
const LINEAGE_FILE: &str = "lineage";

/// Marks a shard's directory as holding a copy of a shard another node leads,
/// whose contents are therefore in no log of this node's.
///
/// Placement is a file someone may edit while the node is down. Opened as the
/// leader's, a directory with this in it is not to be rebuilt from this node's
/// log: the log does not have it.
pub(crate) const COPY_FILE: &str = "copy";

/// The WAL directory for one stream.
///
/// A single-stream index keeps the historical `wal/`, so an index written
/// before streams existed opens unchanged and one written now is readable by
/// a build without them. Several streams each get a directory beside it.
fn stream_wal_dir(dir: &Path, streams: usize, i: usize) -> PathBuf {
    if streams == 1 {
        dir.join("wal")
    } else {
        dir.join(format!("wal-{i}"))
    }
}

/// The checkpoint key for one stream's log, for the same reason.
/// Marks a checkpoint key as another node's log rather than this one's.
const PEER_SOURCE_PREFIX: &str = "peer:";

/// Marks a checkpoint key as a shard read out of a bucket.
///
/// Distinct from the peer prefix because the two are not interchangeable to
/// anything that reads them: a peer follower is pushed to and an object
/// follower is not, so code that asks "will writes arrive here on their
/// own" gets a different answer for each.
const OBJECT_SOURCE_PREFIX: &str = "object:";

fn stream_source_name(base: &str, streams: usize, i: usize) -> String {
    if streams == 1 {
        base.to_string()
    } else {
        format!("{base}#{i}")
    }
}

/// Refuse an index whose logs were written with a different number of streams.
///
/// Which stream holds a document is decided by hashing its id against the
/// stream count. Open the same logs under a different count and the hash sends
/// a document to a stream that does not hold its history: part of its past
/// replays and part does not, and the index comes up quietly wrong. There is
/// no safe reading of that layout, so this refuses instead of guessing.
fn check_stream_layout(dir: &Path, streams: usize) -> Result<()> {
    // How many streams the logs on disk were written with: `wal/` means one,
    // `wal-0..wal-n` means n+1. An index with no logs yet matches anything.
    const LOOK_UP_TO: usize = 1024;
    let found_single = has_files(&dir.join("wal"));
    let highest_numbered = (0..LOOK_UP_TO)
        .filter(|i| has_files(&dir.join(format!("wal-{i}"))))
        .max();

    let on_disk = match (found_single, highest_numbered) {
        (false, None) => return Ok(()), // nothing written yet
        (true, None) => 1,
        (false, Some(highest)) => highest + 1,
        // Both layouts present at once is not something this code can produce.
        (true, Some(_)) => {
            return Err(WagonError::Storage(format!(
                "{} holds both a single `wal/` and numbered `wal-N/` logs. Only one of \
                 those can be the index's history, and there is no way to tell which, \
                 so this will not guess",
                dir.display()
            )))
        }
    };

    if on_disk == streams {
        return Ok(());
    }
    Err(WagonError::BadRequest(format!(
        "this index was written with {on_disk} write stream(s) and is being opened with \
         {streams}. Which stream holds a document is decided by hashing its id against \
         the stream count, so under a different count part of a document's history \
         would replay and part would not. Open it with --write-streams {on_disk}, or \
         reindex into a new index"
    )))
}

/// The document an operation is about, for routing. Distinct from `op_id`,
/// which answers a different question -- whether the write has a document
/// whose prior version matters -- and so leaves out deletes.
fn routing_id(op: &WriteOp) -> Option<&str> {
    match op {
        WriteOp::Index { doc, .. } => Some(doc.id.as_str()),
        WriteOp::Update { id, .. }
        | WriteOp::Delete { id, .. }
        | WriteOp::Counters { id, .. }
        | WriteOp::DocPut { id, .. }
        | WriteOp::DocDelete { id } => Some(id.as_str()),
        // Touches whatever matches, which can be in any stream.
        WriteOp::DeleteByQuery { .. } => None,
    }
}

impl IndexCtx {
    /// The stream that owns a document.
    ///
    /// A document always routes to the same stream, so its own writes stay in
    /// order even though streams are not ordered against each other. FNV-1a
    /// rather than the standard hasher: the mapping has to be the same in
    /// every process and every release, because it decides which log a
    /// document's history is in.
    fn stream_of(&self, id: &str) -> usize {
        if self.streams.len() == 1 {
            return 0;
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in id.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        (h % self.streams.len() as u64) as usize
    }

    /// The stream an operation belongs to, or `None` when it touches documents
    /// that may be spread across all of them.
    fn stream_for(&self, op: &WriteOp) -> Option<usize> {
        routing_id(op).map(|id| self.stream_of(id))
    }

    fn stats(&self) -> IndexStats {
        IndexStats {
            num_docs: self.index.reader().num_docs(),
            num_doc_store_records: self.docs.count() as u64,
            doc_store_hits: self.docs.hit_miss().0,
            doc_store_misses: self.docs.hit_miss().1,
            num_counter_records: self.counters.len() as u64,
            // Across every stream: one index, so one set of numbers. The
            // offsets are per stream, and a sum is the only honest summary
            // of "how much log is behind this index".
            last_offset: self.streams.iter().map(|s| s.writer.next_offset()).sum(),
            committed_offset: self.streams.iter().map(|s| s.writer.committed_next()).sum(),
        }
    }

    /// Commit if the schema's cadence has elapsed. Says whether it did.
    fn tick(&self) -> Result<bool> {
        // One commit for the index, not one per stream: a commit covers the
        // whole index whichever writer runs it, so letting each stream keep
        // its own cadence multiplies the segment churn and the merging by the
        // number of streams for an identical result.
        let writers: Vec<_> = self.streams.iter().map(|s| s.writer.clone()).collect();
        let committed = Writer::maybe_commit_group(&writers)?;
        // Releasing is the caller's, not this shard's. The log belongs to the
        // whole index, so what this shard has snapshotted past says nothing
        // about what a sibling still needs; `release_shared_logs` takes the
        // minimum over all of them. An unsharded index is the same code with
        // one shard in the minimum.
        Ok(committed)
    }
}

/// Who this node thinks it is, and under which leadership it writes.
///
/// One lock for both, because they are one fact. A role without its epoch is
/// a leader that cannot stamp its writes; an epoch without its role is a
/// number nobody uses. Read together on every write, and changed together or
/// not at all.
#[derive(Debug, Clone, PartialEq)]
pub struct Leadership {
    pub role: Role,
    pub epoch: Epoch,
}

/// One logical index: a single physical index when unsharded, N when sharded.
///
/// The distinction is load-bearing rather than cosmetic. An unsharded index is
/// exactly what it was before sharding existed -- one directory, one name, one
/// of everything -- so every index already on disk opens unchanged and nothing
/// routes or merges on its behalf. Sharding is the other case entirely.
struct Shards {
    schema: Arc<IndexSchema>,
    /// Never empty. Element `i` holds the documents whose routing key hashes
    /// to `i`, which is the whole of the placement rule.
    ///
    /// `None` where the shard belongs to another node. A node opens only what
    /// it holds, so a distributed index is a full set of slots of which this
    /// node has filled some -- the shard numbering stays the index's, not the
    /// node's, because that numbering is what the routing hash produces and
    /// what every node has to agree on.
    parts: Vec<Option<Arc<IndexCtx>>>,
    /// Where each shard lives: every copy, primary first, when the index
    /// names nodes at all. Empty for an index that does not.
    owners: Vec<Vec<String>>,
    /// Held shared by everything that writes to these shards or snapshots
    /// them, and exclusively to rebuild or close them. False once closed: a
    /// request that looked the index up just before has to look again.
    open: parking_lot::RwLock<bool>,
}

/// A shard that is not on this node.
#[derive(Debug, Clone)]
pub struct Elsewhere {
    pub index: String,
    pub shard: usize,
    pub node: String,
}

impl std::fmt::Display for Elsewhere {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "shard {} of index `{}` is held by node `{}`, not by this one",
            self.shard, self.index, self.node
        )
    }
}

impl Shards {
    fn is_sharded(&self) -> bool {
        self.parts.len() > 1
    }

    /// Every shard this node holds, in shard order.
    ///
    /// Not every shard of the index: on a distributed index the rest are on
    /// other nodes. Work that is a node's own -- committing, syncing,
    /// snapshotting, releasing logs -- wants exactly this set.
    fn all(&self) -> Vec<Arc<IndexCtx>> {
        self.parts.iter().flatten().cloned().collect()
    }

    /// The shards this node leads: the ones whose writes are recorded in
    /// this node's own log.
    ///
    /// Everything to do with the local log is over these and not over
    /// [`Self::all`]. A replica shard is held here and searched here, but
    /// its history lives in another node's log, so it must neither be
    /// written to locally nor have its fence advanced by local records --
    /// its offsets count a different sequence, and mixing the two would
    /// make the primary's next push land as a duplicate or a gap depending
    /// on which log had got further.
    fn led(&self) -> Vec<Arc<IndexCtx>> {
        self.parts
            .iter()
            .flatten()
            .filter(|ctx| !ctx.follows_anyone())
            .cloned()
            .collect()
    }

    /// Whether this node holds a copy of every shard of the index, which is
    /// the only case in which a scatter over `all()` is a scatter over the
    /// index.
    fn whole_index_is_here(&self) -> bool {
        self.parts.iter().all(Option::is_some)
    }

    /// Whether this node is the primary for every shard.
    ///
    /// Not the same question as [`Self::whole_index_is_here`], and the
    /// difference is the whole of replication. A node mirroring another
    /// holds a copy of every shard and can answer a read from all of them,
    /// but it may only write to the ones it leads -- and it should not read
    /// from a replica while the primary is up, because the replica is a
    /// moment behind. Both paths ask this, not that.
    fn primary_for_whole_index(&self, node_id: &str) -> bool {
        (0..self.parts.len()).all(|shard| match self.primary_of(shard) {
            // An index that names no nodes is wholly this node's.
            None => true,
            Some(primary) => primary == node_id,
        })
    }

    /// Refuse work that has to see every shard when some are on other nodes.
    ///
    /// Everything this guards would otherwise answer from the shards that
    /// happen to be here and look like a complete answer: a count short by
    /// the other nodes' documents, a search missing their hits, a delete that
    /// left the document where it actually was. Partial is worse than
    /// refused, because refused is visible.
    fn require_whole_index(&self, what: &str) -> Result<()> {
        if self.whole_index_is_here() {
            return Ok(());
        }
        let elsewhere: Vec<String> = self
            .parts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.is_none())
            .map(|(i, _)| format!("{i} on `{}`", self.owner(i).node))
            .collect();
        Err(WagonError::BadRequest(format!(
            "{what} has to see every shard of index `{}`, and this node does not hold \
             shard(s) {}. Answering from the shards here would be a partial answer \
             reported as a whole one. Searches do scatter across nodes and merge; \
             this does not, because what it returns cannot be merged from parts. A \
             request carrying a routing key goes to one shard and works.",
            self.schema.name,
            elsewhere.join(", ")
        )))
    }

    /// The node holding a shard, for an error that says where to go.
    fn owner(&self, shard: usize) -> Elsewhere {
        Elsewhere {
            index: self.schema.name.clone(),
            shard,
            node: self
                .owners
                .get(shard)
                .and_then(|copies| copies.first())
                .cloned()
                .unwrap_or_else(|| "unknown".into()),
        }
    }

    /// The shards this node should work on: the ones named, or all of its
    /// own when none are.
    ///
    /// A shard named here that this node does not hold is an error rather
    /// than a shard skipped. The caller asked for it by number because it
    /// decided this node would answer for it; answering without it would be
    /// a result short by a shard that looked complete.
    fn chosen(&self, only: Option<&[usize]>) -> Result<Vec<Arc<IndexCtx>>> {
        let Some(only) = only else {
            return Ok(self.all());
        };
        let mut out = Vec::with_capacity(only.len());
        for shard in only {
            out.push(Arc::clone(self.at(*shard)?));
        }
        Ok(out)
    }

    /// The node that applies writes for a shard.
    fn primary_of(&self, shard: usize) -> Option<&str> {
        self.copies(shard).first().map(String::as_str)
    }

    /// Every node holding a copy of a shard, the primary first. Empty for
    /// an index that names no nodes.
    fn copies(&self, shard: usize) -> &[String] {
        self.owners.get(shard).map(Vec::as_slice).unwrap_or(&[])
    }

    /// One shard by its index-wide number, if this node holds it.
    fn at(&self, shard: usize) -> Result<&Arc<IndexCtx>> {
        match self.parts.get(shard) {
            Some(Some(ctx)) => Ok(ctx),
            Some(None) => Err(WagonError::BadRequest(format!(
                "{}. Send this request to that node: it was not one this node \
                 could forward",
                self.owner(shard)
            ))),
            None => Err(WagonError::Internal(format!(
                "shard {shard} is out of range for index `{}`, which has {}",
                self.schema.name,
                self.parts.len()
            ))),
        }
    }

    /// The shard holding documents with this routing key.
    fn route(&self, routing_key: &str) -> Result<&Arc<IndexCtx>> {
        self.at(self.schema.shard_of(routing_key))
    }

    /// Which shard, or shards, a write belongs to.
    ///
    /// Two regimes, and the difference is the whole cost of naming a routing
    /// field. Routing on the document id -- the default -- means every write
    /// carries its own address: the id is in the operation, so one shard takes
    /// it and the rest never hear about it.
    ///
    /// Routing on a named field means only operations carrying a document can
    /// be placed. A delete or a counter bump arrives with an id and nothing
    /// else, and the id says nothing about where the document went, so those
    /// go to every shard. That is correct -- only the shard holding the
    /// document does anything -- and it is the price OpenSearch charges too,
    /// which is why its API lets a caller pass `routing` on a delete.
    fn route_write(&self, op: &WriteOp) -> Result<ShardsFor> {
        if !self.is_sharded() {
            return Ok(ShardsFor::One(0));
        }
        // Deleting by query can match anything anywhere.
        if matches!(op, WriteOp::DeleteByQuery { .. }) {
            return Ok(ShardsFor::Every);
        }
        match self.schema.routing_field.as_deref() {
            None => {
                // Routing on the id, which every placeable operation carries.
                let id = write_op_id(op).ok_or_else(|| {
                    WagonError::Internal(format!("write operation has no id to route on: {op:?}"))
                })?;
                Ok(ShardsFor::One(self.schema.shard_of(id)))
            }
            Some(field) => match routing_value(op, field) {
                Some(key) => Ok(ShardsFor::One(self.schema.shard_of(&key))),
                // An indexing write must say where it goes: placing it by
                // guesswork would put the document somewhere no query routed
                // on that field will ever look.
                None if matches!(op, WriteOp::Index { .. }) => {
                    Err(WagonError::BadRequest(format!(
                        "index `{}` routes on `{field}`, but the document does not carry it",
                        self.schema.name
                    )))
                }
                None => Ok(ShardsFor::Every),
            },
        }
    }

    /// Which shards could hold the document with this id.
    ///
    /// One, when routing is on the id, because the id is the address. Every
    /// shard when a routing field is named, since the id then says nothing
    /// about placement -- the same reason OpenSearch wants `routing` on a get.
    fn shard_indices_for_id(&self, id: &str) -> Vec<usize> {
        if !self.is_sharded() {
            return vec![0];
        }
        if self.schema.routing_field.is_none() {
            return vec![self.schema.shard_of(id)];
        }
        (0..self.parts.len()).collect()
    }

    /// The shards to ask for a document, in order.
    ///
    /// Refuses when any shard that could hold the document is on another
    /// node, rather than answering from the ones here. Dropping those
    /// quietly would turn "it is on node b" into "no such document", which
    /// is the same answer a caller gets for a document that never existed.
    fn lookup_by_id(&self, id: &str) -> Result<Vec<&Arc<IndexCtx>>> {
        let candidates = self.shard_indices_for_id(id);
        if let Some(missing) = candidates.iter().find(|i| self.parts[**i].is_none()) {
            return Err(WagonError::BadRequest(format!(
                "{}, and it could hold `{id}`. Ask that node; a lookup here would \
                 report the document as missing rather than as elsewhere",
                self.owner(*missing)
            )));
        }
        Ok(candidates
            .into_iter()
            .filter_map(|i| self.parts[i].as_ref())
            .collect())
    }

    /// Any shard, for work that reads the schema and not the documents --
    /// analysing text, reporting the mapping. Every shard carries the same
    /// schema, so the choice does not matter.
    fn any(&self) -> Result<&Arc<IndexCtx>> {
        self.parts.iter().flatten().next().ok_or_else(|| {
            WagonError::BadRequest(format!(
                "this node holds no shard of index `{}`, so it cannot answer for it",
                self.schema.name
            ))
        })
    }

    /// The one and only shard, for an operation that has not been taught to
    /// work across several.
    ///
    /// This refuses rather than quietly returning shard zero. Returning it
    /// would make a sharded index answer with a fraction of its documents and
    /// look like it had worked, which is the worst failure available here: it
    /// is wrong, it is silent, and the answer is plausible. An error names the
    /// operation so there is something to fix.
    fn sole(&self, operation: &str) -> Result<&Arc<IndexCtx>> {
        if self.is_sharded() {
            return Err(WagonError::BadRequest(format!(
                "{operation} does not support a sharded index yet ({} shards)",
                self.parts.len()
            )));
        }
        self.at(0)
    }
}

/// The physical name of one shard, which is what travels in a write event.
/// Unsharded indices keep their bare name so nothing about them changes.
fn shard_name(index: &str, shard: usize, shards: usize) -> String {
    if shards <= 1 {
        index.to_string()
    } else {
        format!("{index}${shard}")
    }
}

/// Split a physical name back into its logical index and shard number.
fn split_shard_name(physical: &str) -> (&str, usize) {
    match physical.rsplit_once('$') {
        Some((index, n)) => match n.parse() {
            Ok(n) => (index, n),
            Err(_) => (physical, 0),
        },
        None => (physical, 0),
    }
}

pub struct TantivyEngine {
    opts: EngineOptions,
    /// Changed by `promote` and `demote`, read on every write.
    leadership: RwLock<Leadership>,
    /// The publish and poll loops, when replication goes through a bucket.
    /// Held so that dropping the engine stops them.
    replication_tickers: parking_lot::Mutex<Vec<crate::object_replication::Ticker>>,
    schemas: SchemaRegistry,
    indices: RwLock<BTreeMap<String, Arc<Shards>>>,
    tokenizers: TokenizerManager,
    cursor_key: CursorKey,
    ready: AtomicBool,
    recovered: Mutex<Recovered>,
    /// Scrolls open on this node. See [`scroll`].
    scrolls: scroll::Scrolls,
    /// Held while an index is created, deleted, placed or given fields. Each
    /// of those reads the schema, does something slow, and writes it back.
    schema_change: Mutex<()>,
    /// Held while generations are fetched and opened, so that a shard's
    /// snapshots are not replaced under a change of who leads it. Taken before
    /// `schema_change`.
    fetching: Mutex<()>,
    /// Indices that exist and are not in `indices` for the moment, because
    /// they are being closed and opened again, or because that failed and why.
    reopening: parking_lot::Mutex<BTreeMap<String, Option<String>>>,
    reopened: parking_lot::Condvar,
    /// What is kept of each log for other nodes, by index and stream.
    held: parking_lot::Mutex<HashMap<(String, String), SharedHeld>>,
}

/// The part of `query` that names the streaming slice, as a query of its own.
///
/// Only a `term` or `terms` on the key counts, and only where it genuinely
/// constrains every document the query can match: at the top level, or inside
/// a `bool`'s `must` or `filter`. A clause under `should` does not, because
/// another `should` could match a document from a different slice, and a
/// clause under `must_not` constrains the opposite way. Getting that wrong
/// would silently read the wrong slice and answer confidently from it.
fn streaming_slice(query: &Query, key: &str) -> Option<Query> {
    match query {
        Query::Term { field, .. } | Query::Terms { field, .. } if field == key => {
            Some(query.clone())
        }
        Query::Bool { must, filter, .. } => must
            .iter()
            .chain(filter.iter())
            .find_map(|q| streaming_slice(q, key)),
        Query::ConstScore { query, .. } | Query::ScriptScore { query, .. } => {
            streaming_slice(query, key)
        }
        _ => None,
    }
}

impl TantivyEngine {
    /// Open the data directory: read every declared schema, restore each index's
    /// newest snapshot, replay its WAL tail. Returns not-ready; the caller flips
    /// readiness once it is willing to serve.
    pub fn open(opts: EngineOptions) -> Result<Self> {
        wagon_core::fsutil::create_dir_all(&opts.data_dir)?;
        // Shards on their way in or out when the last run ended.
        wagon_core::fsutil::remove_dir_all(&opts.data_dir.join(crate::relocate::WORK_DIR))?;
        let schemas = SchemaRegistry::open(opts.data_dir.join("schemas"))?;
        let cursor_key = match &opts.cursor_secret {
            Some(secret) => CursorKey::new(secret),
            None => {
                tracing::warn!(
                    "no cursor secret configured; cursors are signed with a process-local key \
                     and will not be accepted by another replica"
                );
                CursorKey::process_local()
            }
        };

        let engine = TantivyEngine {
            tokenizers: wagon_index::default_tokenizers(),
            replication_tickers: parking_lot::Mutex::new(Vec::new()),
            leadership: RwLock::new(Leadership {
                role: opts.role,
                epoch: opts.epoch.clone(),
            }),
            opts,
            schemas,
            indices: RwLock::new(BTreeMap::new()),
            cursor_key,
            ready: AtomicBool::new(false),
            recovered: Mutex::new(Recovered::default()),
            scrolls: scroll::Scrolls::new(),
            schema_change: Mutex::new(()),
            fetching: Mutex::new(()),
            reopening: Default::default(),
            reopened: Default::default(),
            held: Default::default(),
        };
        let indices = engine.opts.data_dir.join("indices");
        settle_directories(&indices, &engine.schemas)?;

        let mut recovered = Recovered::default();
        for schema in engine.schemas.all() {
            let schema = engine.adopt_rebuilt(&schema)?;
            let ctx = engine.open_shards(schema.clone(), &mut recovered)?;
            engine.indices.write().insert(schema.name.clone(), ctx);
            recovered.indices += 1;
        }
        tracing::info!(
            indices = recovered.indices,
            snapshots_restored = recovered.snapshots_restored,
            discarded_unsynced = recovered.discarded_unsynced,
            replayed = recovered.replayed,
            "recovery complete"
        );
        *engine.recovered.lock() = recovered;

        // A leader on a shared log claims a fresh epoch before it serves
        // anything.
        //
        // Not cosmetic. The epoch is not persisted and the events stamped with
        // it are, so a leader that restarted without re-claiming would come
        // back unclaimed, replay its own higher-epoch events, and then fence
        // every write it made afterwards -- refusing all of them, as a node
        // that has lost its leadership should, except that it has not lost it
        // and there is nobody else to send them to. That is the rollout path:
        // restarting the leader is the last step of every rolling update.
        //
        // Claiming here also gets the ordering right for free. The new epoch
        // is the log's end offset, which is at least as large as any epoch
        // already in the log, so a leader that restarts while another node has
        // been promoted in the meantime loses the tie-break or the comparison
        // and stays fenced -- which is correct, because it is no longer the
        // leader.
        if engine.opts.role == Role::Leader && engine.opts.kafka_brokers.is_some() {
            engine.promote()?;
        }

        Ok(engine)
    }

    pub fn recovered(&self) -> Recovered {
        self.recovered.lock().clone()
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::SeqCst);
    }

    /// Commit every index whose cadence has elapsed, and release the log each
    /// one's newest snapshot covers. The server's commit timer calls this.
    pub fn commit_tick(&self) {
        // By index rather than by shard, because the release at the end has to
        // see every shard of an index at once.
        let indices: Vec<Arc<Shards>> = self.indices.read().values().cloned().collect();
        for shards in indices {
            // Being rebuilt or closed, either of which commits what matters.
            let Some(open) = shards.open.try_read() else {
                continue;
            };
            if !*open {
                continue;
            }
            let parts = shards.all();
            // Shards commit at the same time, because a commit is a disk-bound
            // serialize-and-fsync that holds every writer of its own shard shut
            // for its whole duration, and each shard is a separate Tantivy
            // index that knows nothing of its siblings. Walking them in a loop
            // made one tick cost the sum of eight commits on one core while the
            // other thirty-one idled, which is why adding shards never bought
            // any write throughput. The release below still waits for all of
            // them: it needs the minimum over every shard, so it cannot run
            // until each has reported.
            let committed = if parts.len() < 2 {
                parts.first().is_some_and(|ctx| match ctx.tick() {
                    Ok(did) => did,
                    Err(e) => {
                        tracing::warn!(index = %ctx.name, error = %e, "commit tick failed");
                        false
                    }
                })
            } else {
                std::thread::scope(|scope| {
                    let running: Vec<_> = parts
                        .iter()
                        .map(|ctx| scope.spawn(move || (ctx.name.clone(), ctx.tick())))
                        .collect();
                    let mut any = false;
                    for handle in running {
                        match handle.join() {
                            Ok((_, Ok(did))) => any |= did,
                            Ok((name, Err(e))) => {
                                tracing::warn!(index = %name, error = %e, "commit tick failed")
                            }
                            Err(_) => tracing::warn!(
                                index = %shards.schema.name,
                                "a shard's commit panicked"
                            ),
                        }
                    }
                    any
                })
            };
            if !committed {
                continue;
            }
            if let Err(e) = self.release_logs(&shards) {
                tracing::warn!(index = %shards.schema.name, error = %e, "releasing the log failed");
            }
        }
    }

    /// [`release_shared_logs`] for the logs these shards write to.
    fn release_logs(&self, shards: &Shards) -> Result<()> {
        let Some(led) = shards.led().into_iter().next() else {
            return Ok(());
        };
        let logs: Vec<_> = led.streams.iter().map(|s| s.shared.clone()).collect();
        release_shared_logs(&logs, shards, &self.fed(shards))
    }

    /// Flush every WAL to the OS and, under `SyncPolicy::Interval`, to the disk.
    pub fn sync_logs(&self) {
        // Once per log. Every shard of an index names the same ones, and
        // syncing a file sixteen times because sixteen shards share it is
        // fifteen syscalls for nothing.
        let indices: Vec<Arc<Shards>> = self.indices.read().values().cloned().collect();
        for shards in indices {
            let Some(ctx) = shards.all().into_iter().next() else {
                continue;
            };
            for stream in &ctx.streams {
                if let Err(e) = stream.shared.log.sync() {
                    tracing::warn!(index = %ctx.name, error = %e, "WAL sync failed");
                }
            }
        }
    }

    /// Stop the snapshot schedulers, taking one last snapshot of each index —
    /// the difference between replaying seconds of log on the next boot and
    /// replaying a whole interval of it.
    pub fn shutdown(&self) {
        for ctx in self.all() {
            let scheduler = ctx.scheduler.lock().take();
            if let Some(s) = scheduler {
                if let Err(e) = s.shutdown(Some(ctx.snapshotter.as_ref())) {
                    tracing::error!(index = %ctx.name, error = %e, "final snapshot failed");
                }
            }
            // One commit covers every stream, as above.
            let writers: Vec<_> = ctx.streams.iter().map(|s| s.writer.clone()).collect();
            if let Err(e) = Writer::commit_group_now(&writers) {
                tracing::error!(index = %ctx.name, error = %e, "final commit failed");
            }
            for stream in &ctx.streams {
                if let Err(e) = stream.shared.log.sync() {
                    tracing::error!(index = %ctx.name, error = %e, "final WAL sync failed");
                }
            }
        }
    }

    /// Every physical index, shards included. Used by the paths that act on
    /// all of them regardless of which logical index they belong to: shutdown,
    /// the commit tick, boot.
    fn all(&self) -> Vec<Arc<IndexCtx>> {
        self.indices
            .read()
            .values()
            .flat_map(|s| s.all().to_vec())
            .collect()
    }

    /// One logical index, with however many shards it has.
    fn shards(&self, index: &str) -> Result<Arc<Shards>> {
        let deadline = Instant::now() + REOPEN_WAIT;
        loop {
            // Under the lock that a reopen holds to say it has finished, so
            // it cannot finish between the look and the wait.
            let mut reopening = None;
            loop {
                let open = self.indices.read();
                if let Some(shards) = open.get(index) {
                    return Ok(shards.clone());
                }
                drop(open);
                if reopening.is_some() {
                    break;
                }
                reopening = Some(self.reopening.lock());
            }
            let mut reopening = reopening.expect("just locked");
            match reopening.get(index) {
                None => return Err(WagonError::IndexNotFound(index.to_string())),
                Some(Some(why)) => {
                    return Err(WagonError::Storage(format!(
                        "index `{index}` was closed and could not be opened again: {why}. Its \
                         data is on the disk; restart this node to open it"
                    )))
                }
                Some(None) => {
                    if self
                        .reopened
                        .wait_until(&mut reopening, deadline)
                        .timed_out()
                    {
                        return Err(WagonError::Timeout(REOPEN_WAIT.as_millis() as u64));
                    }
                }
            }
        }
    }

    /// Do something that needs the index to stay open while it runs: any
    /// write, and any snapshot.
    fn while_open<T>(&self, index: &str, run: impl FnOnce(&Arc<Shards>) -> Result<T>) -> Result<T> {
        loop {
            let shards = self.shards(index)?;
            let open = shards
                .open
                .try_read_for(REOPEN_WAIT)
                .ok_or(WagonError::Timeout(REOPEN_WAIT.as_millis() as u64))?;
            if *open {
                return run(&shards);
            }
        }
    }

    /// Stop everything that works on these shards and let go of their
    /// directories, so that they can be opened again or removed.
    ///
    /// The caller holds `open` exclusively, so no write is under way and none
    /// will begin. Searches and scrolls that hold the shards go on reading
    /// what they had.
    fn close(&self, shards: &Shards, open: &mut bool) -> Result<()> {
        *open = false;
        for part in shards.all() {
            drop(part.scheduler.lock().take());
            part.follower.lock().clear();
            part.index.close()?;
            for stream in &part.streams {
                stream.shared.log.sync()?;
            }
        }
        Ok(())
    }

    /// The body of `apply`, against a context the caller already holds.
    ///
    /// Split out so a rebuild can write into the index it is staging, which is
    /// not in the name map yet and so cannot be looked up.
    #[allow(clippy::needless_pass_by_value)]
    fn apply_to(&self, ctx: &Arc<IndexCtx>, op: WriteOp) -> Result<WriteAck> {
        // A follower never appends. That is the whole of what makes it one:
        // however many nodes are running, exactly one writes to each index's
        // log, so one-writer-per-index holds across the set and not merely
        // inside one process.
        //
        // First, before any precondition is checked. Checked second, a delete
        // of a document this node has not yet replicated came back "document
        // not found" -- true, unhelpful, and it would have sent whoever read
        // it looking for missing data instead of at the node they addressed.
        //
        // And here rather than at the router, because this is the one place
        // every write passes through: the Elasticsearch-compatible routes, the
        // bulk path and `wagonctl` all arrive here, and a guard per entry point
        // is a guard that eventually gets forgotten at one of them.
        // One read, held across the stamping below: a promotion landing between
        // the guard and the stamp would write a leader's event under the old
        // follower's epoch, which every applier would then fence.
        let leadership = self.leadership.read().clone();
        if leadership.role == Role::Follower {
            return Err(follower_refusal());
        }

        if ctx.follows_anyone() {
            let how = if ctx.follows_object() {
                "which publishes them to the bucket this node reads"
            } else {
                "which replicates them here"
            };
            return Err(WagonError::BadRequest(format!(
                "shard `{}` is a copy of one another node leads; writes to it must \
                 go to that node, {how}. Applying it locally would give the two \
                 copies different histories.",
                ctx.name
            )));
        }
        let stream = match ctx.stream_for(&op) {
            Some(i) => &ctx.streams[i],
            // Touches documents in every stream, so it has to be ordered
            // against every stream. Rare enough -- retention, mostly -- that
            // stopping the index for it is the right trade.
            None => {
                return self
                    .apply_across_all_streams(ctx, &leadership, vec![op])
                    .remove(0)
            }
        };
        let guard = stream.shared.write_lock.lock();
        let mut batch = stream.shared.log.batch();
        // No siblings: an unsharded index is the only writer on its log, so
        // nothing here has to be told where the log reached.
        let mut span = BatchSpan::default();
        let out = stamp_and_apply(ctx, &mut span, &stream.writer, &leadership, &mut batch, op);
        let flushed = batch.finish();
        drop(guard);
        flushed?;
        out
    }

    /// A run of operations on one stream, under that stream's lock.
    ///
    /// The results come back paired with the positions the operations had in
    /// the caller's list, because a caller that sent one list expects one list
    /// back in the order it sent.
    fn apply_run(
        &self,
        ctx: &Arc<IndexCtx>,
        stream: &Stream,
        leadership: &Leadership,
        run: Vec<(usize, WriteOp)>,
        out: &mut [Result<WriteAck>],
    ) {
        let guard = stream.shared.write_lock.lock();
        let mut batch = stream.shared.log.batch();
        let mut span = BatchSpan::default();
        let mut applied: Vec<usize> = Vec::with_capacity(run.len());
        for (at, op) in run {
            out[at] = stamp_and_apply(ctx, &mut span, &stream.writer, leadership, &mut batch, op);
            applied.push(at);
        }
        let flushed = batch.finish();
        drop(guard);

        // The run's records reached the OS together or not at all. If that
        // push failed, every operation in the run that had reported success is
        // applied in memory but may not be in the log, so none of them can be
        // acknowledged: the caller is told they failed, which is the one answer
        // that does not overstate what is on disk.
        if let Err(e) = flushed {
            let reason = e.to_string();
            for at in applied {
                if out[at].is_ok() {
                    out[at] = Err(WagonError::Internal(format!(
                        "the write log could not be flushed, so this operation is not \
                         durable even though it was applied in memory: {reason}"
                    )));
                }
            }
        }
    }

    /// The address of the node holding a shard.
    fn peer_url(&self, index: &str, shards: &Shards, shard: usize) -> Result<String> {
        let node = shards.owner(shard).node;
        self.opts.peers.get(&node).cloned().ok_or_else(|| {
            WagonError::Internal(format!(
                "index `{index}` places shard {shard} on node `{node}`, which has no \
                 address. This should have been caught when the index opened."
            ))
        })
    }

    /// One append run over a shared log, for operations bound for several
    /// shards of one index.
    ///
    /// The lock and the batch belong to the log, which every shard of the
    /// index shares, so this is one critical section and one flush no matter
    /// how many shards the run touches. Each record is shown to every shard's
    /// writer: the one whose index it names applies it, and the rest advance
    /// their fence past it, which is what keeps them able to accept the next
    /// record addressed to them.
    fn apply_sharded_run(
        &self,
        shards: &Shards,
        leadership: &Leadership,
        stream: usize,
        run: Vec<(usize, Arc<IndexCtx>, WriteOp)>,
        out: &mut [Option<Result<WriteAck>>],
    ) {
        let here = shards.led();
        // Every writer on this log: the shards this node leads, which are
        // exactly the ones sharing it. A shard on another node has its own
        // log over there and nothing to do with this one's offsets, and so
        // does a copy of one held here -- its writer counts the offsets of
        // the log it follows.
        let writers: Vec<Arc<Writer>> = here
            .iter()
            .map(|p| p.streams[stream].writer.clone())
            .collect();
        let Some(shared) = here.first().map(|p| p.streams[stream].shared.clone()) else {
            // Nothing here to append to. `apply_batch` has already refused
            // every write to a shard this node only follows, so a run that
            // gets here has a shard it leads.
            return;
        };

        let guard = shared.write_lock.lock();
        let mut batch = shared.log.batch();
        let mut applied: Vec<usize> = Vec::with_capacity(run.len());
        let mut span = BatchSpan::default();
        for (slot, ctx, op) in run {
            let writer = ctx.streams[stream].writer.clone();
            let ack = stamp_and_apply(&ctx, &mut span, &writer, leadership, &mut batch, op);
            out[slot] = Some(ack);
            applied.push(slot);
        }
        // Every other shard's writer learns where the log got to, once,
        // rather than being handed each of this batch's events in turn.
        // Their fences end up exactly where the old per-event fan-out put
        // them; the difference is one lock each instead of one per event.
        if let Some(end) = span.end {
            for w in &writers {
                w.skip_to(end);
            }
        }
        let flushed = batch.finish();
        drop(guard);

        // As for an unsharded run: if the push to the OS failed, nothing in
        // the run can be acknowledged, however much of it applied in memory.
        if let Err(e) = flushed {
            let reason = e.to_string();
            for slot in applied {
                if matches!(out[slot], Some(Ok(_))) {
                    out[slot] = Some(Err(WagonError::Internal(format!(
                        "the write log could not be flushed, so this operation is not \
                         durable even though it was applied in memory: {reason}"
                    ))));
                }
            }
        }
    }

    /// A run containing an operation that touches documents in more than one
    /// stream. Every stream is held still for the whole run, so the operations
    /// apply in exactly the order they were sent.
    ///
    /// The record for such an operation is appended to *every* stream's log,
    /// not just one. Recovery replays the streams one after another rather
    /// than interleaved, so an operation whose effect depends on what other
    /// streams hold has to appear in each of their histories at the point it
    /// happened. Put a `delete_by_query` in one log only and a restart would
    /// run it before the other streams had replayed the documents it was
    /// meant to delete, and those documents would come back. Applying it once
    /// per stream costs a repeat of an already rare operation; getting it
    /// wrong costs deleted documents returning from the dead.
    fn apply_across_all_streams(
        &self,
        ctx: &Arc<IndexCtx>,
        leadership: &Leadership,
        ops: Vec<WriteOp>,
    ) -> Vec<Result<WriteAck>> {
        let _guards: Vec<_> = ctx
            .streams
            .iter()
            .map(|s| s.shared.write_lock.lock())
            .collect();
        let mut batches: Vec<_> = ctx.streams.iter().map(|s| s.shared.log.batch()).collect();
        // One per stream, because each stream has its own batch and so its
        // own first offset.
        let mut spans: Vec<BatchSpan> = (0..batches.len()).map(|_| BatchSpan::default()).collect();
        let mut out: Vec<Result<WriteAck>> = Vec::with_capacity(ops.len());

        for op in ops {
            match ctx.stream_for(&op) {
                // Routed by id, exactly as it would be on its own: order is
                // already guaranteed by the locks held across the whole run.
                Some(i) => {
                    let ack = stamp_and_apply(
                        ctx,
                        &mut spans[i],
                        &ctx.streams[i].writer,
                        leadership,
                        &mut batches[i],
                        op,
                    );
                    out.push(ack);
                }
                None => {
                    let mut first: Option<Result<WriteAck>> = None;
                    let mut failure: Option<WagonError> = None;
                    for (i, stream) in ctx.streams.iter().enumerate() {
                        let ack = stamp_and_apply(
                            ctx,
                            &mut spans[i],
                            &stream.writer,
                            leadership,
                            &mut batches[i],
                            op.clone(),
                        );
                        match ack {
                            Ok(ack) => {
                                if first.is_none() {
                                    first = Some(Ok(ack));
                                }
                            }
                            // One stream refusing means the operation is in
                            // some histories and not others, which is worse
                            // than it having failed outright. Say it failed.
                            Err(e) => failure = Some(e),
                        }
                    }
                    out.push(match failure {
                        Some(e) => Err(e),
                        None => first.unwrap_or_else(|| {
                            Err(WagonError::Internal("an index has no write streams".into()))
                        }),
                    });
                }
            }
        }

        let mut flush_error = None;
        for batch in batches {
            if let Err(e) = batch.finish() {
                flush_error = Some(e.to_string());
            }
        }
        if let Some(reason) = flush_error {
            for slot in out.iter_mut() {
                if slot.is_ok() {
                    *slot = Err(WagonError::Internal(format!(
                        "the write log could not be flushed, so this operation is not \
                         durable even though it was applied in memory: {reason}"
                    )));
                }
            }
        }
        out
    }

    /// [`apply_to`](Self::apply_to) for a run of operations, under one lock.
    ///
    /// Each operation still applies before the next one is looked at, so a
    /// request that indexes a document and then updates it behaves exactly as
    /// two requests would. What the run saves is the overhead around that: the
    /// index's write lock, the log's lock and the push of the log's buffer to
    /// the OS are paid once instead of once per document.
    /// A write that has to reach every shard, because the operation does not
    /// say which one holds the document -- a delete or a counter bump under a
    /// named routing field, or a delete by query.
    ///
    /// Exactly one shard can hold a given id, so at most one of these does any
    /// work and the rest answer `DocNotFound`. That makes the result rule
    /// simple: a success anywhere is the answer, and only if no shard had the
    /// document is it genuinely not found. Returning the first shard's reply
    /// would report "not found" for most successful deletes.
    /// An operation for every shard: a delete by query, or one named by an id
    /// whose shard the routing field cannot name.
    ///
    /// One run on the shared log, like any other: a record per shard, every
    /// writer seeing all of them and applying the one that names it. Done as
    /// a separate run per shard, each would advance the shared offset past
    /// the others and the next write to any of them would be refused as a gap.
    ///
    /// A delete reaches shards that do not hold the document, so `DocNotFound`
    /// from some of them is the normal case and only means something when it
    /// comes from all.
    fn apply_to_every(&self, shards: &Arc<Shards>, op: &WriteOp) -> Result<WriteAck> {
        shards.require_whole_index("an operation that cannot be placed on one shard")?;
        let leadership = self.leadership.read().clone();
        if leadership.role == Role::Follower {
            return Err(follower_refusal());
        }
        let parts = shards.led();
        let Some(first) = parts.first() else {
            return Err(WagonError::BadRequest(
                "this node leads no shard of this index, so it cannot apply an \
                 operation that spans every shard. Send it to a node that leads one."
                    .to_string(),
            ));
        };
        let streams = first.streams.len();

        let mut missing: Option<WagonError> = None;
        let mut applied: Option<WriteAck> = None;
        let mut failure: Option<WagonError> = None;

        // Every stream, because an operation that can match anything can match
        // documents written through any of them.
        for stream in 0..streams {
            let writers: Vec<Arc<Writer>> = parts
                .iter()
                .map(|p| p.streams[stream].writer.clone())
                .collect();
            let shared = first.streams[stream].shared.clone();
            let guard = shared.write_lock.lock();
            let mut batch = shared.log.batch();
            let mut span = BatchSpan::default();
            for part in &parts {
                let writer = part.streams[stream].writer.clone();
                match stamp_and_apply(
                    part,
                    &mut span,
                    &writer,
                    &leadership,
                    &mut batch,
                    op.clone(),
                ) {
                    Ok(ack) => applied = Some(ack),
                    Err(WagonError::DocNotFound(id)) => {
                        missing.get_or_insert(WagonError::DocNotFound(id));
                    }
                    // Anything else is a real failure. Reporting success
                    // because another shard was fine would hide it.
                    Err(e) => {
                        failure.get_or_insert(e);
                    }
                }
            }
            // As in `apply_sharded_run`: the writers that did not own any
            // of these events are told where the log reached, once.
            if let Some(end) = span.end {
                for w in &writers {
                    w.skip_to(end);
                }
            }
            let flushed = batch.finish();
            drop(guard);
            if let Err(e) = flushed {
                return Err(WagonError::Internal(format!(
                    "the write log could not be flushed, so this operation is not durable \
                     even though it was applied in memory: {e}"
                )));
            }
        }

        if let Some(e) = failure {
            return Err(e);
        }
        applied.map_or_else(
            || Err(missing.unwrap_or_else(|| WagonError::Internal("index has no shards".into()))),
            Ok,
        )
    }

    /// A run of operations on an index that is being held open.
    fn apply_batch_to(
        &self,
        index: &str,
        shards: &Arc<Shards>,
        ops: Vec<WriteOp>,
    ) -> Vec<Result<WriteAck>> {
        if !shards.is_sharded() {
            return match shards.at(0) {
                Ok(ctx) => self.apply_many_to(ctx, ops),
                Err(e) => {
                    let reason = e.to_string();
                    ops.iter()
                        .map(|_| Err(WagonError::BadRequest(reason.clone())))
                        .collect()
                }
            };
        }

        // Sharded: one append run for the whole request, not one per shard.
        //
        // The shards share their log, so the run is grouped by *stream* and
        // not by shard: every operation in a stream's group goes into one
        // batch and the batch is flushed once, however many shards it touched.
        // That is the whole point of sharing the log. Grouped by shard instead,
        // a sixteen-shard index paid sixteen fsyncs where an unsharded one
        // paid one, and gave up about four fifths of its write throughput for
        // it -- 11,697 documents a second against 58,348, measured over
        // 200,000 of them with a sync on every write.
        let here = shards.all();
        let Some(first) = here.first() else {
            let reason = format!("this node holds no shard of index `{index}`");
            return ops
                .iter()
                .map(|_| Err(WagonError::BadRequest(reason.clone())))
                .collect();
        };
        let streams = first.streams.len();
        let mut results: Vec<Option<Result<WriteAck>>> = (0..ops.len()).map(|_| None).collect();

        let leadership = self.leadership.read().clone();
        if leadership.role == Role::Follower {
            return ops.iter().map(|_| Err(follower_refusal())).collect();
        }

        // (slot, shard, op) per stream, each group keeping its arrival order.
        // The shard travels as its context and not as its number: a shard
        // number is the index's, and this node holds a subset of them, so
        // using one to index this node's list is how a four-shard index split
        // across two nodes reaches past the end of a list of two.
        let mut groups: Vec<Vec<(usize, Arc<IndexCtx>, WriteOp)>> = vec![Vec::new(); streams];
        let run_groups = |groups: &mut Vec<Vec<(usize, Arc<IndexCtx>, WriteOp)>>,
                          results: &mut Vec<Option<Result<WriteAck>>>| {
            for (stream, run) in groups.iter_mut().enumerate() {
                if !run.is_empty() {
                    let run = std::mem::take(run);
                    self.apply_sharded_run(shards, &leadership, stream, run, results);
                }
            }
        };
        for (slot, op) in ops.into_iter().enumerate() {
            let mut spanning = None;
            match shards.route_write(&op) {
                Ok(ShardsFor::One(shard)) => match shards.at(shard) {
                    // A copy that takes a write its leader never saw has it
                    // overwritten by the next one the leader sends.
                    Ok(ctx) if ctx.follows_anyone() => {
                        results[slot] = Some(Err(WagonError::NotLeader(format!(
                            "this node holds a replica of shard {shard} of index `{index}`; \
                             node `{}` applies its writes",
                            shards.owner(shard).node
                        ))));
                    }
                    Ok(ctx) => match ctx.stream_for(&op) {
                        Some(stream) => groups[stream].push((slot, ctx.clone(), op)),
                        None => {
                            spanning = Some(op);
                        }
                    },
                    // The shard is on another node.
                    Err(e) => results[slot] = Some(Err(e)),
                },
                Ok(ShardsFor::Every) => spanning = Some(op),
                Err(e) => results[slot] = Some(Err(e)),
            }
            // Touches every shard or every stream: rare, and done on its own
            // rather than given a second batching path. In its place, though:
            // a request that deletes a document and then writes it again
            // means the document to be there.
            if let Some(op) = spanning {
                run_groups(&mut groups, &mut results);
                results[slot] = Some(self.apply_to_every(shards, &op));
            }
        }
        run_groups(&mut groups, &mut results);
        results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| Err(WagonError::Internal("write was never routed".into())))
            })
            .collect()
    }

    fn apply_many_to(&self, ctx: &Arc<IndexCtx>, ops: Vec<WriteOp>) -> Vec<Result<WriteAck>> {
        let leadership = self.leadership.read().clone();
        if leadership.role == Role::Follower {
            return ops.iter().map(|_| Err(follower_refusal())).collect();
        }

        // An operation that touches every stream cannot be reordered against
        // the rest of the run, so a run containing one is done the strict way.
        if ops.iter().any(|op| ctx.stream_for(op).is_none()) {
            return self.apply_across_all_streams(ctx, &leadership, ops);
        }

        let mut out: Vec<Result<WriteAck>> = (0..ops.len())
            .map(|_| Err(WagonError::Internal("not applied".into())))
            .collect();

        if ctx.streams.len() == 1 {
            let run: Vec<(usize, WriteOp)> = ops.into_iter().enumerate().collect();
            self.apply_run(ctx, &ctx.streams[0], &leadership, run, &mut out);
            return out;
        }

        // Split the run by stream, each group keeping the order it arrived in.
        // Two writes to one document are always in the same group, because the
        // group is chosen by hashing the document's id, so "index it, then
        // update it" still behaves as two requests would. Writes to different
        // documents may now be applied in a different order than they were
        // sent, which was never something a bulk request could rely on.
        let mut groups: Vec<Vec<(usize, WriteOp)>> = vec![Vec::new(); ctx.streams.len()];
        for (at, op) in ops.into_iter().enumerate() {
            let s = ctx.stream_for(&op).expect("checked above");
            groups[s].push((at, op));
        }
        // One stream's lock at a time, never two: another request's writes to
        // another stream run alongside these instead of queueing behind them,
        // which is the whole point of having more than one.
        for (i, run) in groups.into_iter().enumerate() {
            if run.is_empty() {
                continue;
            }
            self.apply_run(ctx, &ctx.streams[i], &leadership, run, &mut out);
        }
        out
    }
}

/// Let the shared logs drop records every shard of the index has applied.
///
/// A shard used to do this for itself, which was safe only while the log was
/// its own. Shared, the log holds records for all of them, and a shard that
/// has snapshotted past offset 900 says nothing about a sibling still at 400.
/// So the release point is the minimum across shards: the one offset past
/// which no shard needs anything.
///
/// Nor past what a copy on another node has yet to be sent. A copy the log no
/// longer reaches has to be sent the whole shard, and until it is there the
/// writes acknowledged meanwhile are on this node alone.
fn release_shared_logs(logs: &[Arc<SharedLog>], shards: &Shards, copies: &[String]) -> Result<()> {
    for (i, shared) in logs.iter().enumerate() {
        let Some(release) = &shared.release else {
            continue;
        };
        let mut source = release.lock();
        // Every led shard's writer, so the minimum is over all of them. A
        // shard whose stream is missing would make this unsound, so take the
        // whole set or none. A replica's writer is left out on purpose: it
        // tracks another node's log, so it sits at an offset in a different
        // sequence and would pin this log forever.
        let here = shards.led();
        let writers: Vec<_> = here
            .iter()
            .filter_map(|p| p.streams.get(i).map(|s| s.writer.clone()))
            .collect();
        if writers.len() != here.len() {
            continue;
        }
        let held = shared.held.lock().first_needed(copies);
        let min = writers.iter().map(|w| w.durable_next()).chain(held).min();
        let min = min.unwrap_or(0);
        // One step of conservatism, as `Writer::release_log` takes for a log
        // of its own: the source keeps the record at the offset it is told, so
        // an off-by-one anywhere costs one extra record rather than recovery.
        if min > 0 {
            use wagon_ingest::source::EventSource as _;
            source.commit_offset(min - 1)?;
        }
    }
    Ok(())
}

/// What a deposed leader says to a write its own fence has just discarded.
///
/// The record is in the shared log and nothing can take it out again: every
/// node, this one included, reads it, sees an epoch older than the leadership
/// it knows about, and drops it. So this is not a refusal in the ordinary
/// sense -- the write *happened* to the log and then happened to nobody -- and
/// the one thing that must not follow is a 201.
///
/// The loss is also recorded where an operator can see it without reading a
/// client's error: a `warn` naming the offset, both epochs and the shard, and
/// `wagon_fenced_writes_total`. A full divergence log -- the fenced records
/// kept somewhere they can be replayed against the new leader -- is a larger
/// design than it looks (it needs a durable store of its own, a retention
/// policy, and a reconciliation pass that can tell a genuinely superseded
/// write from one that merely raced), so it is deliberately not half-built
/// here. What is here makes the loss countable and attributable, which is the
/// part that cannot wait.
fn fenced_refusal(
    index: &str,
    offset: LogOffset,
    wrote_under: &Epoch,
    superseded_by: &Epoch,
) -> WagonError {
    metrics::counter!("wagon_fenced_writes_total", "index" => index.to_string()).increment(1);
    tracing::warn!(
        index,
        offset,
        wrote_at = wrote_under.at,
        wrote_by = %wrote_under.by,
        current_at = superseded_by.at,
        current_by = %superseded_by.by,
        "fenced write: this node's leadership was superseded, so the record it \
         appended at this offset will be discarded by every node including this \
         one. The client was told the write failed; the record cannot be withdrawn"
    );
    WagonError::NotLeader(format!(
        "this node is no longer the leader of shard `{index}`: it writes under epoch \
         {}/`{}` and the log has already moved on to {}/`{}`. The write was NOT applied, \
         here or anywhere -- the record reached the log at offset {offset} and every node \
         discards it. Retry it against the current leader.",
        wrote_under.at, wrote_under.by, superseded_by.at, superseded_by.by
    ))
}

/// What a follower says to a write. See [`TantivyEngine::apply_to`].
fn follower_refusal() -> WagonError {
    WagonError::BadRequest(
        "this node is a follower and does not accept writes. Send them to the \
         leader, which appends to the shared log; this node applies what it \
         finds there"
            .into(),
    )
}

/// How far one run of appends has got in the shared log.
///
/// Both halves are needed by the shards that did *not* own a given record:
/// `start` is how far back a writer may jump its fence (only over this
/// batch's records, never over anything older), and `end` is where the log
/// reached, which is what they are told once at the end of the run.
///
/// `end` moves on every append, including one whose operation was then
/// refused. The record is in the log whatever the caller was told, and a
/// writer that was not brought past it sees the *next* batch as a gap and
/// fails it with an internal error -- which is how a refusal for one shard
/// turned into a 500 for the shard next door.
#[derive(Default)]
struct BatchSpan {
    start: Option<LogOffset>,
    end: Option<LogOffset>,
}

/// Check one operation's preconditions, write it to the log and apply it.
///
/// The caller holds the index's write lock and the log's batch for the whole
/// run: the writer refuses an offset that is not exactly the next one, so two
/// threads interleaving an append with an apply would look like a gap in the
/// log.
/// Append one operation and apply it.
///
/// `writers` is every writer that shares the log this batch is appending to:
/// one for an unsharded index, and one per shard for a sharded one. They all
/// have to see the record, because each keeps a fence against the log's
/// offsets and refuses a gap. A writer whose index the event does not name
/// advances its fence and applies nothing -- the same path `Writer` already
/// takes for an event belonging to another index -- so the owner applies and
/// the rest merely keep up.
fn stamp_and_apply(
    ctx: &Arc<IndexCtx>,
    // How far this batch has appended. Its `start` is set by the first
    // append and read by every one after it: a writer may jump its fence
    // over records inside this batch -- those are the other shards' -- and
    // over nothing older. See `Writer::apply_after_foreign`.
    span: &mut BatchSpan,
    // The writer that owns this event -- this shard's, on this stream.
    // Not every writer on the log: see `Writer::apply_after_foreign` for
    // why handing the event to all of them was costing nearly half the
    // indexing throughput at sixteen shards.
    writer: &Arc<Writer>,
    leadership: &Leadership,
    batch: &mut wagon_ingest::write_log::LogBatch<'_>,
    op: WriteOp,
) -> Result<WriteAck> {
    {
        let index = ctx.name.as_str();
        // Preconditions worth refusing before the event reaches the log: a
        // failed apply still advances the writer's fence, so an event that was
        // never going to work is better not written down at all.
        let id: Option<DocId> = op_id(&op).map(str::to_string);
        let existed = id.as_ref().map(|id| ctx.docs.contains(id)).unwrap_or(false);
        // A delete leaves nothing to read a version from. It is one more change
        // to the document, and counts as one.
        let deletes = match &op {
            WriteOp::Delete { id, .. } => Some(ctx.docs.version(id))
                .filter(|v| *v > 0)
                .map(version::next),
            _ => None,
        };
        // A counter write never touches the document store, so `existed`
        // above cannot speak for it: the record it creates is the counter
        // row. Asked before the apply, because after it the row is always
        // there.
        // Taken from the variant, not from `id` above: `op_id` deliberately
        // reports None for a counter write, because a counter write is not a
        // change to a document and most callers of `op_id` are asking about
        // documents. It still has an id, and this is the one thing that
        // needs it.
        let counters_existed = match &op {
            WriteOp::Counters { id, .. } => Some(ctx.counters.has(id)),
            _ => None,
        };
        match &op {
            WriteOp::Delete { id, .. } | WriteOp::DocDelete { id } => {
                if !ctx.docs.contains(id) && ctx.index.get_document(id)?.is_none() {
                    return Err(WagonError::DocNotFound(id.clone()));
                }
            }
            WriteOp::Update {
                id, upsert: None, ..
            } if ctx.index.get_document(id)?.is_none() => {
                return Err(WagonError::DocNotFound(id.clone()));
            }
            _ => {}
        }

        let mut event = WriteEvent {
            offset: 0,
            index: index.to_string(),
            ts: now_ms(),
            op,
            // Which leadership this was written under. A single-writer
            // deployment leaves it unclaimed and nothing is ever fenced,
            // which is right: there is only one writer to fence.
            epoch: leadership.epoch.clone(),
        };

        let offset = batch.append(&mut event)?;
        let start = *span.start.get_or_insert(offset);
        // Before the apply, and whatever the apply says: from here the
        // record exists and every writer on this log has to end up past it.
        span.end = Some(offset + 1);
        // A fenced outcome is an `Ok` from the writer, and rightly so: on the
        // replay and follower paths it is the ordinary thing that happens to
        // a superseded leader's record and must not stop either loop. Here it
        // is the opposite. This is the one path that answers a client, and
        // answering 201 to a write that no node will hold is the data loss
        // this guards against: the client believes it, nothing has it, and
        // nothing anywhere says so.
        match writer.apply_after_foreign(&event, start)? {
            ApplyOutcome::Fenced(at) => {
                return Err(fenced_refusal(
                    writer.index_name(),
                    at,
                    &event.epoch,
                    &writer.current_epoch(),
                ))
            }
            // The log gave this write an offset the shard is already past.
            // `Wal::catch_up_to` is what rules that out; if something defeats
            // it, the client must not be told the write is there.
            ApplyOutcome::Skipped(at) => {
                return Err(WagonError::Internal(format!(
                    "shard `{}` has already applied offset {at}, so this write was not \
                     applied: the log is behind the shard. Restart this node",
                    writer.index_name()
                )))
            }
            ApplyOutcome::Applied(_) | ApplyOutcome::Foreign(_) => {}
        }

        let version = id.as_ref().map(|id| ctx.docs.version(id));
        let after = deletes.or(version.filter(|v| *v > 0));
        Ok(WriteAck {
            offset,
            version: after.map(version::revision),
            seq: after.map(version::seq),
            created: match counters_existed {
                Some(existed) => !existed,
                None => version.is_some() && !existed,
            },
        })
    }
}

impl TantivyEngine {
    /// What this node currently is.
    pub fn leadership(&self) -> Leadership {
        self.leadership.read().clone()
    }

    /// Take leadership of every index on this node.
    ///
    /// The epoch is the log's end offset at this moment, paired with this
    /// node's name. A later promotion always reads a larger end offset than
    /// an earlier one unless nothing was written in between, and the name
    /// settles that case -- not in anyone's favour, but in the same way on
    /// every node, which is the only property that matters.
    ///
    /// Promotion does not wait for this node to be caught up, and deliberately
    /// so: a node that cannot reach the end of the log is exactly the node you
    /// are promoting away from. What makes this safe is not that the new
    /// leader is ahead, but that the old one's writes stop counting the moment
    /// this epoch appears in the log.
    ///
    /// Idempotent. Promoting a leader again re-reads the end offset and takes
    /// a fresh epoch, which is harmless: a larger epoch from the same node
    /// fences nothing of its own that has already been applied.
    pub fn promote(&self) -> Result<Leadership> {
        // Refused without a shared log, for the same reason demotion is: there
        // is nobody to take leadership from.
        //
        // It also used to lose data. An epoch is not persisted but the events
        // stamped with it are, so a promoted single-writer node came back from
        // a restart unclaimed, replayed its own higher-epoch events, and then
        // fenced every write it made afterwards -- accepting them, returning
        // 201, and discarding them. A fenced write is refused now rather than
        // acknowledged, so the same mistake would cost availability instead of
        // data; it is still a mistake, and there is a test for exactly that.
        if self.opts.kafka_brokers.is_none() {
            return Err(WagonError::BadRequest(
                "this node has no shared log, so there is no leadership to take: it is \
                 already the only writer. Start it with --kafka-brokers to run it as one \
                 of several replicas"
                    .into(),
            ));
        }

        let mut at = 0;
        for ctx in self.all() {
            for stream in &ctx.streams {
                if let Some(end) = stream.shared.log.end_offset()? {
                    at = at.max(end);
                }
            }
        }

        let next = Leadership {
            role: Role::Leader,
            epoch: Epoch {
                at,
                by: self.opts.node_id.clone(),
            },
        };

        // Stop following before accepting writes, not after. A node that is
        // both applying the log and appending to it would hand its own writer
        // two sources for one offset space.
        for ctx in self.all() {
            ctx.follower.lock().clear();
        }

        *self.leadership.write() = next.clone();
        tracing::warn!(
            at = next.epoch.at,
            by = %next.epoch.by,
            "promoted to leader"
        );
        Ok(next)
    }

    /// Give up leadership and go back to reading the log.
    ///
    /// Stops accepting writes first, then starts following from wherever this
    /// node's writer has got to. In between, this node is neither writing nor
    /// reading, which is correct: it is not the leader any more and it has not
    /// missed anything yet.
    ///
    /// On a node with no shared log this is refused. There is nothing to
    /// follow, so a demoted node would refuse every write and never receive
    /// another -- a silent outage dressed as a successful API call.
    pub fn demote(&self) -> Result<Leadership> {
        if self.opts.kafka_brokers.is_none() {
            return Err(WagonError::BadRequest(
                "this node has no shared log to follow, so it cannot be demoted: it would \
                 refuse every write and never receive another. Start it with \
                 --kafka-brokers to run it as a replica"
                    .into(),
            ));
        }

        let next = Leadership {
            role: Role::Follower,
            // The epoch is kept rather than cleared. It is a record of the
            // last leadership this node held, and clearing it would let a
            // re-promotion look like a first one.
            epoch: self.leadership().epoch,
        };
        *self.leadership.write() = next.clone();

        for ctx in self.all() {
            let mut slot = ctx.follower.lock();
            if slot.is_empty() {
                *slot = ctx
                    .streams
                    .iter()
                    .map(|stream| {
                        follower::Follower::start(
                            ctx.name.clone(),
                            stream.shared.source_name.clone(),
                            stream.shared.log.clone(),
                            Arc::clone(&stream.writer),
                            stream.writer.next_offset(),
                        )
                    })
                    .collect();
            }
        }

        tracing::warn!("demoted to follower");
        Ok(next)
    }

    /// Open every shard of one logical index.
    ///
    /// An unsharded index opens in its own directory under its own name,
    /// exactly as it always has: `shards: 1` is not a special case of
    /// sharding here, it is the original path untouched, so nothing already
    /// on disk moves or is rewritten.
    ///
    /// A sharded index opens N of them under `indices/{name}/shard-{i}`, each
    /// a complete index in its own right -- own writer, own write streams, own
    /// WAL, own snapshots. That is what makes a shard the unit of write
    /// parallelism rather than another lock to contend on.
    fn open_shards(&self, schema: IndexSchema, recovered: &mut Recovered) -> Result<Arc<Shards>> {
        let name = schema.name.clone();
        let base = self.opts.data_dir.join("indices").join(&name);
        let n = schema.shards.max(1);
        // `--writer-threads` is what the operator is willing to spend on this
        // index, not what each of its shards may spend. Handing every shard
        // the whole figure is how sixteen shards came to ask for thirty-two
        // threads on a ten-core machine, and it cost two thirds of the write
        // throughput: 11,697 documents a second against 29,415 once divided,
        // measured over 200,000 documents. At least one each, so a shard
        // count above the budget still writes.
        let threads_each = (self.opts.writer_threads / n).max(1);
        // Which of these shards are this node's. An index that names no nodes
        // is wholly this node's, which is the single-machine engine.
        //
        // A copy is a copy: a node opens a shard it is a replica of exactly
        // as it opens one it is primary for. The difference between the two
        // is who may apply a write, not who holds the data -- a replica that
        // did not open its shard could not serve a read from it, which is
        // half of what a replica is for.
        let mine: Vec<bool> = (0..n)
            .map(|i| match schema.shard_nodes.as_ref() {
                None => true,
                Some(nodes) => nodes.copies(i).contains(&self.opts.node_id),
            })
            .collect();
        if !mine.iter().any(|m| *m) {
            return Err(WagonError::BadRequest(format!(
                "index `{name}` places its {n} shard(s) on {:?}, and this node is \
                 `{}`: it holds none of them. Give this node one of those ids with \
                 --node-id, or open the index on a node that is named.",
                schema.nodes(),
                self.opts.node_id
            )));
        }
        // Every node named by the index has to be reachable, and that is
        // worth finding out now rather than on the first request that needs
        // it: a placement pointing at a node nobody configured is a
        // deployment mistake, not a runtime condition to degrade through.
        for node in schema.nodes() {
            if node != self.opts.node_id && !self.opts.peers.contains_key(node) {
                return Err(WagonError::BadRequest(format!(
                    "index `{name}` places shards on node `{node}`, which is not in \
                     this node's peers. Pass --peer {node}=<url>."
                )));
            }
        }

        // One set of logs for the whole index. Every shard appends to these,
        // so a request that touches several of them is one append run and one
        // fsync, as it is for an unsharded index.
        //
        // The logs are this node's: they carry the writes to the shards it
        // holds. A distributed index has one such log per node, not one for
        // the index, because a log that spanned machines would be the very
        // thing the shards were split up to avoid.
        let logs = self.open_shared_logs(&name, &base)?;
        let shard_dir = |i: usize| {
            if n == 1 {
                base.clone()
            } else {
                base.join(format!("shard-{i}"))
            }
        };
        let leads = |i: usize| {
            schema
                .shard_nodes
                .as_ref()
                .and_then(|nodes| nodes.primary(i))
                .is_none_or(|primary| primary == self.opts.node_id)
        };
        // Before anything reads the logs: none of them may end before a
        // snapshot of a shard that writes to it does.
        let mut snapshots = Vec::new();
        for i in (0..n).filter(|i| mine[*i] && leads(*i)) {
            snapshots.push(self.snapshotter(&shard_dir(i))?.newest()?.map(|(at, _)| at));
        }
        for shared in &logs {
            if let WriteLog::Local(wal) = &shared.log {
                let covered = || {
                    snapshots
                        .iter()
                        .map(|at| wagon_snapshot::resume_offset(at.as_ref(), &shared.source_name))
                };
                if let (Some(lowest), Some(highest)) = (covered().min(), covered().max()) {
                    wal.catch_up_to(lowest, highest)?;
                }
            }
        }

        let mut parts: Vec<Option<Arc<IndexCtx>>> = Vec::with_capacity(n);
        for (i, &is_mine) in mine.iter().enumerate() {
            if !is_mine {
                parts.push(None);
                continue;
            }
            let dir = shard_dir(i);
            // Whose writes this shard follows, when they are not its own,
            // and by which route. A peer replica's events come over the
            // wire from the node that leads the shard; an object replica's
            // come out of a bucket, on nobody's schedule but the poller's.
            let leader = schema
                .shard_nodes
                .as_ref()
                .and_then(|nodes| nodes.primary(i))
                .filter(|primary| *primary != self.opts.node_id);
            let following = match (leader, self.opts.object_replication.is_some()) {
                (None, _) => Following::Nobody,
                (Some(_), true) => Following::Object,
                (Some(primary), false) => Following::Peer(primary.to_string()),
            };
            let ctx = self.open_one(
                shard_name(&name, i, n),
                dir,
                schema.clone(),
                recovered,
                threads_each,
                &logs,
                &following,
            )?;
            let copies = schema.shard_nodes.as_ref();
            let copied = copies.is_some_and(|nodes| nodes.copies(i).len() > 1);
            if copied && !ctx.follows_anyone() && ctx.lineage.lock().is_none() {
                // From before copies were compared by it. They are sent again
                // once, because until then a copy that had dropped documents
                // looked no different from one that had not.
                ctx.begin_lineage(false)?;
            }
            parts.push(Some(ctx));
        }
        let shards = Arc::new(Shards {
            owners: schema
                .shard_nodes
                .as_ref()
                .map(|n| n.shards().map(|(_, c)| c.to_vec()).collect())
                .unwrap_or_default(),
            schema: Arc::new(schema),
            parts,
            open: parking_lot::RwLock::new(true),
        });
        // Now that every shard has replayed, the shared logs can drop what all
        // of them are past. Doing this per shard, as an unshared log allowed,
        // would drop records a slower shard still needs.
        release_shared_logs(&logs, &shards, &self.fed(&shards))?;
        Ok(shards)
    }

    /// The addresses of the nodes with copies of the shards led here.
    fn fed(&self, shards: &Shards) -> Vec<String> {
        // Its copies read the bucket. There is nothing to send them.
        if self.opts.object_replication.is_some() {
            return Vec::new();
        }
        let mut urls = Vec::new();
        for shard in 0..shards.parts.len() {
            // Only the primary ships a shard's writes; a replica has none of
            // its own to ship.
            if shards.primary_of(shard) != Some(self.opts.node_id.as_str()) {
                continue;
            }
            for node in shards.copies(shard).iter().skip(1) {
                if let Some(url) = self.opts.peers.get(node) {
                    if !urls.contains(url) {
                        urls.push(url.clone());
                    }
                }
            }
        }
        urls
    }

    /// The logs an index's shards share: one per write stream.
    ///
    /// They live in the index's own directory, not a shard's, because they do
    /// not belong to a shard. An unsharded index therefore keeps exactly the
    /// layout it had before shards existed.
    fn open_shared_logs(&self, name: &str, base: &Path) -> Result<Vec<Arc<SharedLog>>> {
        let streams_wanted = self.opts.write_streams.max(1);
        if streams_wanted > 1 && self.opts.kafka_brokers.is_some() {
            return Err(WagonError::BadRequest(
                "a replicated index has one log, so it has one write stream. Run with \
                 --write-streams 1, or without --kafka-brokers"
                    .into(),
            ));
        }
        check_stream_layout(base, streams_wanted)?;
        let source_key = if self.opts.kafka_brokers.is_some() {
            KAFKA_SOURCE
        } else {
            WAL_SOURCE
        };

        let mut logs = Vec::with_capacity(streams_wanted);
        for i in 0..streams_wanted {
            let source_name = stream_source_name(source_key, streams_wanted, i);
            let (log, release) = match &self.opts.kafka_brokers {
                None => {
                    let wal = Arc::new(Wal::open(
                        stream_wal_dir(base, streams_wanted, i),
                        WalConfig {
                            sync: self.opts.wal_sync,
                            segment_max_bytes: self.opts.wal_segment_bytes,
                        },
                    )?);
                    let release = WalSource::new(&source_name, wal.clone());
                    (WriteLog::Local(wal), Some(Mutex::new(release)))
                }
                Some(brokers) => {
                    let topic = format!("{}.{}", self.opts.kafka_topic_prefix, name);
                    let kafka = KafkaSource::connect(&source_name, brokers.clone(), &topic)?;
                    tracing::info!(index = %name, %topic, "write log is a Kafka partition");
                    // Nothing to release: retention is the broker's, and dropping
                    // records because *this* node has applied them would be wrong
                    // while another replica is still behind.
                    (WriteLog::Remote(Arc::new(Mutex::new(kafka))), None)
                }
            };
            let key = (name.to_string(), source_name.clone());
            let held = self.held.lock().entry(key).or_default().clone();
            logs.push(Arc::new(SharedLog {
                log,
                release,
                write_lock: Mutex::new(()),
                source_name,
                held,
            }));
        }
        Ok(logs)
    }

    /// Record who holds and leads the shards of `index`, and open it that way.
    ///
    /// A shard that follows another node has its contents in this node's index
    /// and stores and nowhere in this node's log, and one that stops leading
    /// has them in a log that nothing will replay for it again. So every shard
    /// here whose leader changes is snapshotted before the change is written
    /// down: that is what the new role starts from, now and after a crash.
    fn change_placement(&self, index: &str, mut next: IndexSchema) -> Result<()> {
        let _fetching = self.fetching.lock();
        let _changing = self.schema_change.lock();
        // A generation the old leader published and this node has not fetched
        // would be missing from what it leads with, and every other reader of
        // the bucket already has it.
        let from_bucket = self.shards(index).is_ok_and(|shards| {
            shards.parts.iter().enumerate().any(|(i, ctx)| {
                ctx.as_ref().is_some_and(|ctx| ctx.follows_object())
                    && next.shard_nodes.as_ref().and_then(|n| n.primary(i))
                        == Some(self.opts.node_id.as_str())
            })
        });
        if from_bucket {
            self.open_fetched(self.fetch_generations()?)?;
        }
        // `next` was made from the schema as it was before the lock, and
        // fields may have been added since.
        next.fields = self.schemas.get(index)?.fields.clone();
        let shards = self.indices.read().get(index).cloned();
        let Some(shards) = shards else {
            // The last attempt closed it and did not get it open again.
            self.schemas.put(next.clone())?;
            return self.open_again(index, next);
        };
        let mut open = shards.open.write();
        // Asked under the lock, so that of two changes arriving together the
        // newer one stays.
        let current = self.schemas.get(index)?;
        if current.placement_supersedes(&next) {
            return Err(WagonError::NotLeader(format!(
                "the placement of index `{index}` has changed {} times and this is \
                 change {}: it comes from a node that has missed one",
                current.placement_version, next.placement_version
            )));
        }
        let recorded = (|| {
            for (i, ctx) in shards.parts.iter().enumerate() {
                let Some(ctx) = ctx else { continue };
                let leader = next.shard_nodes.as_ref().and_then(|n| n.primary(i));
                if leader != shards.primary_of(i) {
                    // This snapshot has to stay the newest. One taken on the
                    // schedule after it would not say where in this node's
                    // own logs to go on from.
                    drop(ctx.scheduler.lock().take());
                    ctx.snapshot_for_a_new_leader()?;
                } else {
                    ctx.keep_across_a_reopen()?;
                }
            }
            self.schemas.put(next.clone())
        })();
        if let Err(e) = recorded {
            // Reopened as it was, to get back what was stopped above.
            let before = IndexSchema::clone(&current);
            let _ = self.reopen_closing(index, before, &shards, &mut open);
            return Err(e);
        }
        self.reopen_closing(index, next, &shards, &mut open)?;
        // One that came from another node brought contents and no history.
        for (i, ctx) in self.shards(index)?.parts.iter().enumerate() {
            let Some(ctx) = ctx else { continue };
            if shards.parts[i].is_none() && !ctx.follows_anyone() {
                ctx.begin_lineage(false)?;
            }
        }
        Ok(())
    }

    /// Put back the placement that a failed [`change_placement`] replaced. If
    /// it failed before anything changed there is nothing to open again.
    ///
    /// [`change_placement`]: Self::change_placement
    fn undo_placement(&self, index: &str, before: &IndexSchema) {
        let _changing = self.schema_change.lock();
        let mut before = before.clone();
        if let Ok(now) = self.schemas.get(index) {
            before.fields = now.fields.clone();
        }
        let unchanged = self.schemas.get(index).is_ok_and(|now| *now == before);
        if unchanged && self.indices.read().contains_key(index) {
            return;
        }
        if let Err(e) = self.schemas.put(before.clone()) {
            tracing::error!(index, error = %e, "could not put the placement back");
        }
        if let Err(e) = self.reopen_under(index, before.clone()) {
            tracing::error!(index, error = %e, "could not open the index as it was");
        }
    }

    /// Close an index and open it again under a new placement.
    ///
    /// The close has to come first and has to be complete. Tantivy takes a
    /// lock file per directory, so opening the new set while the old one is
    /// still alive fails on every shard this node already held -- which is
    /// every shard that matters, since those are the ones whose leadership
    /// is changing. Taking the old `Arc` out of the map and dropping it
    /// before opening anything is what makes the second open possible.
    fn reopen_under(&self, index: &str, schema: IndexSchema) -> Result<()> {
        let previous = self.indices.read().get(index).cloned();
        match previous {
            Some(shards) => {
                let mut open = shards.open.write();
                self.reopen_closing(index, schema, &shards, &mut open)
            }
            // The last attempt closed it and did not get it open again.
            None => self.open_again(index, schema),
        }
    }

    /// [`reopen_under`](Self::reopen_under), for a caller that already holds
    /// the index still.
    fn reopen_closing(
        &self,
        index: &str,
        schema: IndexSchema,
        shards: &Shards,
        open: &mut bool,
    ) -> Result<()> {
        // Said before the index leaves the map, so that a request finds the
        // one or the other and never concludes that there is no such index.
        self.reopening.lock().insert(index.to_string(), None);
        self.indices.write().remove(index);
        let closed = self.close(shards, open);
        closed
            .and_then(|()| self.open_again(index, schema))
            .inspect_err(|e| self.reopen_failed(index, e))
    }

    fn open_again(&self, index: &str, schema: IndexSchema) -> Result<()> {
        self.reopening.lock().insert(index.to_string(), None);
        let shards = self
            .open_shards(schema, &mut Recovered::default())
            .inspect_err(|e| self.reopen_failed(index, e))?;
        self.indices.write().insert(index.to_string(), shards);
        self.reopening.lock().remove(index);
        self.reopened.notify_all();
        Ok(())
    }

    fn reopen_failed(&self, index: &str, e: &WagonError) {
        tracing::error!(index, error = %e, "the index was closed and could not be opened again");
        self.reopening
            .lock()
            .insert(index.to_string(), Some(e.to_string()));
        self.reopened.notify_all();
    }

    /// Rebuild an index that is one shard under other fields, and open it so.
    ///
    /// The caller holds `schema_change`.
    fn rebuild_under(&self, index: &str, shards: &Shards, next: IndexSchema) -> Result<()> {
        let ctx = shards.sole("rebuilding an index")?;
        let mut open = shards.open.write();
        // Stopped here and not only when the index is closed: neither may
        // touch the stores or publish a snapshot of the old index while the
        // new one is being made from them.
        drop(ctx.scheduler.lock().take());
        ctx.follower.lock().clear();

        let scratch = ctx.dir.with_file_name(format!("{index}{REBUILD_SUFFIX}"));
        wagon_core::fsutil::remove_dir_all(&scratch)?;
        let rebuilt = self.rebuild_index(ctx, &next, &scratch);
        let removed = wagon_core::fsutil::remove_dir_all(&scratch);
        let count = match rebuilt {
            Ok(count) => count,
            Err(e) => {
                // Nothing was published, so the index is what it was. It goes
                // through a reopen to get back what was stopped above.
                let _ =
                    self.reopen_closing(index, IndexSchema::clone(&ctx.schema), shards, &mut open);
                return Err(e);
            }
        };
        removed?;
        // The snapshot is published and carries the schema, so from here the
        // fields are added whatever happens; see `adopt_rebuilt`.
        self.schemas.put(next.clone())?;
        self.reopen_closing(index, next, shards, &mut open)?;
        tracing::info!(index, documents = count, "rebuilt index with added fields");
        Ok(())
    }

    /// Write every document of `ctx` into a new index under `schema`, and
    /// publish it as the shard's newest snapshot. Returns how many there were.
    fn rebuild_index(&self, ctx: &IndexCtx, schema: &IndexSchema, scratch: &Path) -> Result<usize> {
        let index = Arc::new(WagonIndex::open_with(
            scratch,
            schema.clone(),
            IndexOptions {
                writer_heap_bytes: self.opts.writer_heap_bytes,
                writer_threads: self.opts.writer_threads,
                tokenizers: if schema.analyzers.is_empty() {
                    Some(self.tokenizers.clone())
                } else {
                    None
                },
                background_commit: false,
                search_threads: 1,
                // Opening the snapshot builds them, off to one side.
                background_vector_graphs: false,
                // Synced when the snapshot is.
                durability: wagon_index::Durability::OnDemand,
            },
        )?);
        // What the index lists, not what the document store does: capped, the
        // store holds only the documents used most recently.
        let writers: Vec<_> = ctx.streams.iter().map(|s| s.writer.clone()).collect();
        Writer::commit_group_now(&writers)?;
        let reader = ctx.index.reader();
        let mut count = 0;
        for address in reader.addresses() {
            let (stored, version, source) = reader.rebuildable_at(address)?;
            let (version, body) = match ctx.docs.get(&stored.id)? {
                Some(record) => record,
                None => (version.unwrap_or(1), sink::body_of(&stored, source)?),
            };
            let text = if ctx.docs.is_bounded() {
                Some(serde_json::to_string(&body)?)
            } else {
                None
            };
            let mut doc: wagon_core::doc::Document = serde_json::from_value(body)?;
            doc.id = stored.id;
            index
                .index_doc_new_versioned(&doc, version, text.as_deref())
                .map_err(|e| {
                    WagonError::BadRequest(format!(
                        "no field was added, because document `{}` does not fit: {e}",
                        doc.id
                    ))
                })?;
            count += 1;
        }
        let sink = EngineSink::new(index.clone(), ctx.docs.clone());
        ctx.snapshotter.snapshot_rebuilt(&sink, schema)?;
        index.close()?;
        let _ = std::fs::remove_file(wagon_index::unsynced_marker(scratch));
        Ok(count)
    }

    /// The schema an index is to be opened under: `schema`, with the fields
    /// its newest snapshot was rebuilt with.
    ///
    /// Adding fields publishes the rebuilt index as a snapshot and then writes
    /// the schema. A crash between the two leaves an index holding fields the
    /// schema does not have, and the snapshot carries what is missing.
    fn adopt_rebuilt(&self, schema: &IndexSchema) -> Result<IndexSchema> {
        let mut schema = schema.clone();
        let dir = self.opts.data_dir.join("indices").join(&schema.name);
        if schema.shards.max(1) > 1 || !dir.join("snapshots").is_dir() {
            return Ok(schema);
        }
        let Some((_, Some(rebuilt))) = self.snapshotter(&dir)?.newest()? else {
            return Ok(schema);
        };
        if schema.fields != rebuilt.fields {
            schema.fields = rebuilt.fields;
            tracing::warn!(index = %schema.name, "finishing the addition of fields");
            self.schemas.put(schema.clone())?;
        }
        Ok(schema)
    }

    /// Publish every shard this node leads whose contents have moved on.
    ///
    /// One generation per shard per tick, and only where the committed
    /// offset has advanced: a bucket write costs money and an index nobody
    /// is writing to would otherwise be re-uploaded every interval forever.
    pub fn publish_generations(&self) -> Result<usize> {
        use wagon_core::store::Snapshotter;
        let Some(cfg) = self.opts.object_replication.clone() else {
            return Ok(0);
        };
        let repos = wagon_snapshot::repository::Repositories::load(&self.opts.data_dir)?;
        let repo = repos.get(&cfg.repo)?;
        let scratch = self.opts.data_dir.join("object-replication");
        std::fs::create_dir_all(&scratch)?;

        let mut published = 0;
        for shards in self.all_shards() {
            for ctx in shards.led() {
                let offset: u64 = ctx.streams.iter().map(|s| s.writer.next_offset()).sum();
                let id = crate::object_replication::generation_id(offset);
                let store = repo.store_for(&ctx.name, &scratch)?;
                // The listing is the record of what has been published, so
                // this is also what makes a restarted leader pick up where
                // it left off without keeping a file to say where that was.
                if store.list()?.contains(&id) {
                    continue;
                }

                let local = ctx.snapshotter.snapshot(&Checkpoint::default())?;
                let from = ctx.snapshotter.snapshot_path(&local).ok_or_else(|| {
                    WagonError::Storage(format!("snapshot {local} has no local path"))
                })?;
                let staging = store.staging_dir(&id)?;
                wagon_ingest::fsutil::copy_dir_all(&from, &staging)?;
                // The schema travels with the generation for the same
                // reason it travels with a backup: a follower that has
                // never held this index has no other way to know what the
                // fields mean.
                std::fs::write(
                    staging.join(SCHEMA_FILE),
                    serde_json::to_vec_pretty(ctx.schema.as_ref())
                        .map_err(|e| WagonError::Storage(e.to_string()))?,
                )?;
                wagon_ingest::fsutil::fsync_tree(&staging)?;
                store.publish(&id, &staging)?;
                published += 1;

                // Older generations, beyond what a follower that is a
                // little behind might still be fetching. Keeping them all
                // would grow the bucket without bound; keeping one would
                // delete a generation out from under a slow follower.
                let keep = self.opts.snapshot_retain.max(2);
                let all = store.list()?;
                for stale in all.iter().rev().skip(keep) {
                    if crate::object_replication::generation_offset(stale).is_some() {
                        let _ = store.delete(stale);
                    }
                }
            }
        }
        Ok(published)
    }

    /// Fetch any generation newer than what each followed shard holds.
    ///
    /// Returns the indices that moved, which the caller reopens. The fetch
    /// and the reopen are separated because the fetch is slow and holds no
    /// lock, while the reopen is quick and takes every lock the index has:
    /// doing them together would hold an index closed for the length of a
    /// download.
    pub fn fetch_generations(&self) -> Result<Vec<String>> {
        use wagon_core::store::Snapshotter;
        let Some(cfg) = self.opts.object_replication.clone() else {
            return Ok(Vec::new());
        };
        let repos = wagon_snapshot::repository::Repositories::load(&self.opts.data_dir)?;
        let repo = repos.get(&cfg.repo)?;
        let scratch = self.opts.data_dir.join("object-replication");
        std::fs::create_dir_all(&scratch)?;

        let mut moved = Vec::new();
        for shards in self.all_shards() {
            let mut index_moved = false;
            for ctx in shards.parts.iter().flatten() {
                if !ctx.follows_object() {
                    continue;
                }
                let store = repo.store_for(&ctx.name, &scratch)?;
                let Some(newest) = store
                    .list()?
                    .into_iter()
                    .rfind(|id| crate::object_replication::generation_offset(id).is_some())
                else {
                    // Nothing published yet. Not an error: a follower that
                    // starts before its leader has written anything is a
                    // follower with an empty shard, which is the truth.
                    continue;
                };

                // What this shard already has, which is the newest
                // generation sitting in its own snapshot directory. Asked
                // of the directory rather than kept in memory so that a
                // restart does not re-download what is already here.
                let held = ctx
                    .snapshotter
                    .list()?
                    .into_iter()
                    .rfind(|id| crate::object_replication::generation_offset(id).is_some());
                if held.as_deref() == Some(newest.as_str()) {
                    continue;
                }

                let here = LocalDirStore::new(ctx.dir.join("snapshots"))?;
                let staging = here.staging_dir(&newest)?;
                match store.local_path(&newest) {
                    Some(path) => wagon_ingest::fsutil::copy_dir_all(&path, &staging)?,
                    None => store.fetch(&newest, &staging)?,
                }
                // What this shard had is what the leader had earlier, or what
                // this node wrote while it led. Either way it is superseded,
                // and an open must not have the choice.
                for superseded in here.list()? {
                    here.delete(&superseded)?;
                }
                here.publish(&newest, &staging)?;
                index_moved = true;
                tracing::info!(
                    shard = %ctx.name,
                    generation = %newest,
                    "fetched a generation from the replication bucket"
                );
            }
            if index_moved {
                moved.push(shards.schema.name.clone());
            }
        }
        Ok(moved)
    }

    /// Open what [`fetch_generations`](Self::fetch_generations) brought.
    ///
    /// Reopening is what makes a fetched generation the index: opening
    /// restores the newest snapshot over the live directories, which is the
    /// same path a restart takes, so a follower converges on exactly what a
    /// fresh node reading the same bucket would hold.
    ///
    /// Every index is tried. The error is the first there was.
    fn open_fetched(&self, moved: Vec<String>) -> Result<()> {
        let mut failed = Ok(());
        for index in moved {
            // Deleted while the generation was on its way.
            let Ok(schema) = self.schemas.get(&index) else {
                continue;
            };
            // The leader may have added fields since the last one.
            let opened = self
                .adopt_rebuilt(&schema)
                .and_then(|schema| self.reopen_under(&index, schema));
            match &opened {
                Ok(()) => tracing::info!(%index, "opened a newer generation"),
                Err(e) => tracing::error!(%index, error = %e, "could not open a newer generation"),
            }
            failed = failed.and(opened);
        }
        failed
    }

    /// Start the two background loops object replication needs.
    ///
    /// Takes an `Arc` and keeps only a `Weak`: a ticker owned by the engine
    /// that held an `Arc` to the engine is a cycle, and the engine would
    /// never drop, which on a node that is shutting down means the threads
    /// never stop.
    pub fn start_object_replication(self: &Arc<Self>) {
        use crate::object_replication::Ticker;
        let Some(cfg) = self.opts.object_replication.clone() else {
            return;
        };

        let publisher = Arc::downgrade(self);
        let publish = Ticker::start("wagon-publish", cfg.publish_every, move || {
            let Some(engine) = publisher.upgrade() else {
                return;
            };
            match engine.publish_generations() {
                Ok(0) => {}
                Ok(n) => tracing::debug!(generations = n, "published to the bucket"),
                // Logged and retried on the next tick. A bucket that is
                // briefly unreachable must not take the node down with it:
                // the writes are already durable in this node's own log,
                // and the only cost of a missed publish is that followers
                // stay one generation further behind.
                Err(e) => tracing::error!(error = %e, "publishing to the bucket failed"),
            }
        });

        let puller = Arc::downgrade(self);
        let pull = Ticker::start("wagon-pull", cfg.poll_every, move || {
            let Some(engine) = puller.upgrade() else {
                return;
            };
            let _fetching = engine.fetching.lock();
            let moved = match engine.fetch_generations() {
                Ok(moved) => moved,
                Err(e) => {
                    tracing::error!(error = %e, "fetching from the bucket failed");
                    return;
                }
            };
            let _changing = engine.schema_change.lock();
            if let Err(e) = engine.open_fetched(moved) {
                tracing::error!(error = %e,
                    "could not open the generation just fetched; it stays on \
                     disk and the next tick will try again");
            }
        });

        *self.replication_tickers.lock() = vec![publish, pull];
    }

    /// Every index's shards, for the loops above.
    fn all_shards(&self) -> Vec<Arc<Shards>> {
        self.indices.read().values().cloned().collect()
    }

    fn snapshotter(&self, shard_dir: &Path) -> Result<LocalSnapshotter> {
        LocalSnapshotter::new(
            shard_dir.join("snapshots"),
            LiveDirs::under(shard_dir),
            self.opts.snapshot_retain,
        )
    }

    /// Open one physical index: one Tantivy index, its stores, streams and
    /// snapshotter.
    ///
    /// `name` is the *physical* name, which for a shard is `index$N`. It is
    /// what travels in a `WriteEvent` and what a follower replays, so each
    /// shard needs its own. `schema.name` stays the logical name throughout,
    /// because that is what the API and the schema registry talk about.
    // Eight, because opening a shard needs the whole of its identity: its
    // name, where it lives, which of the index's shards it is, and which
    // node it follows. Bundling them into a struct would move the same
    // fields behind one more name without making any of them optional.
    #[allow(clippy::too_many_arguments)]
    fn open_one(
        &self,
        name: String,
        dir: PathBuf,
        schema: IndexSchema,
        recovered: &mut Recovered,
        writer_threads: usize,
        logs: &[Arc<SharedLog>],
        // How this shard gets its contents: its own writes, a peer's
        // pushes, or a bucket.
        following: &crate::object_replication::Following,
    ) -> Result<Arc<IndexCtx>> {
        wagon_core::fsutil::create_dir_all(&dir)?;
        let live = LiveDirs::under(&dir);

        // A shard whose events live in another node's log has nothing to
        // replay, so its index directory is the only record of what it holds.
        // It therefore keeps Tantivy's durable commit whatever the engine is
        // configured to do -- see `wagon_index::durability` for the invariant
        // this is the exception to.
        let durability = if following.is_follower() {
            wagon_index::Durability::EveryCommit
        } else {
            self.opts.index_durability
        };

        let was_copy = dir.join(COPY_FILE).exists();
        if following.is_follower() && !was_copy {
            wagon_core::fsutil::atomic_write(&dir.join(COPY_FILE), b"")?;
        }

        // (0) Throw away an index directory a previous run left unsynced.
        //     Before the restore, not after: the restore puts files there
        //     that *were* fsynced, and this would discard those too.
        //
        //     What is lost is nothing. If a snapshot exists, step (1) replaces
        //     this directory wholesale anyway; if none does, the writer
        //     replays the log from offset zero and re-upserts every document
        //     that was in it. What is gained is that a directory a power cut
        //     tore -- `meta.json` naming segments whose bytes never left the
        //     page cache -- is never handed to Tantivy, which cannot open it
        //     and could not tell it from an empty index if it could.
        if wagon_index::discard_if_unsynced(&live.index)? {
            recovered.discarded_unsynced += 1;
        }

        // (1) Restore first, with no store open: `restore_latest` replaces the
        //     store directories on disk, it does not reload a running store.
        let snapshotter = self.snapshotter(&dir)?;
        let checkpoint = {
            use wagon_core::store::Snapshotter;
            snapshotter.restore_latest()?
        };
        if checkpoint.is_some() {
            recovered.snapshots_restored += 1;
        } else if !following.is_follower() && !was_copy {
            // With no snapshot the log is replayed from its beginning, which
            // has to be onto nothing. An index the last run left here holds
            // what the log is about to do: an update that creates its
            // document would find that document there already, and add to it.
            wagon_core::fsutil::remove_dir_all(&live.index)?;
            wagon_core::fsutil::remove_dir_all(&live.counters)?;
            wagon_core::fsutil::remove_dir_all(&live.docs)?;
        }
        // (2) Then the three stores, from whatever is now on disk.
        let counters = Arc::new(if has_files(&live.counters) {
            MemCounterStore::restore(&live.counters)?
        } else {
            MemCounterStore::from_schema(&schema)?
        });
        // Document bodies go in a file beside the live directories, not inside
        // one: `docs/` is copied wholesale into every snapshot, and the body
        // file holds garbage from overwrites that a snapshot has no use for.
        // It is rebuilt on open either way, from the snapshot and the log, so
        // whatever a previous run left there is not state.
        let bodies = dir.join("bodies.dat");
        let docs = Arc::new({
            let mut docs = if has_files(&live.docs) {
                MemDocStore::restore_with_spill(&live.docs, &bodies)?
            } else {
                MemDocStore::with_spill(&bodies)?
            };
            // The cap is per shard, because each shard has its own store.
            docs.set_capacity(self.opts.doc_cache_entries);
            docs.set_capacity_bytes(self.opts.doc_cache_bytes);
            docs
        });
        let index = Arc::new(WagonIndex::open_with(
            &live.index,
            schema.clone(),
            IndexOptions {
                writer_heap_bytes: self.opts.writer_heap_bytes,
                writer_threads,
                // The engine-wide set, unless this index defines analyzers
                // of its own -- then it must build its own registry, and
                // handing it this one would silently leave them out. A
                // field naming one would then fail to compile any query,
                // which is how this was found: the unit tests opened the
                // index with `None` and passed while the server did not.
                tokenizers: if schema.analyzers.is_empty() {
                    Some(self.tokenizers.clone())
                } else {
                    None
                },
                // The writer owns the commit cadence: it holds the apply gate
                // across a commit, so the committed offset describes exactly the
                // set of events the commit included.
                background_commit: false,
                search_threads: self.opts.search_threads,
                // Not the commit's job. A `dense_vector` segment's graph takes
                // seconds to minutes to build, and the writer holds the apply
                // gate across a commit -- building there would stall ingestion
                // for the length of a graph. Its own thread, and `knn` scans
                // the new segment until it lands.
                background_vector_graphs: true,
                durability,
            },
        )?);

        // (3) The logs and their writers, resuming where the snapshot left off.
        // A log is either on this disk or on a broker. Which one decides
        // whether this index can be replicated at all, and nothing below here
        // needs to know which it got.
        //
        // Each source name goes into the checkpoint, so they differ between
        // the two, and between streams: a node that changed modes must not
        // resume a Kafka offset against a WAL, or the other way round, and a
        // stream must not resume at another stream's offset. A name a node
        // does not recognise means "no checkpoint", which replays from the
        // start -- slow, and correct.
        let streams_wanted = logs.len();
        // Led from now on, and no snapshot was taken to lead from, which is
        // how it is when the placement changed while the node was down.
        // The checkpoint of a fetched generation has offsets under the same
        // names, and they are the last leader's.
        let becomes_leader = was_copy && !following.is_follower() && {
            use wagon_core::store::Snapshotter as _;
            let fetched = snapshotter
                .list()?
                .last()
                .is_some_and(|id| crate::object_replication::generation_offset(id).is_some());
            let ours = checkpoint.as_ref().is_some_and(|c| {
                logs.iter()
                    .all(|log| c.offsets.contains_key(&log.source_name))
            });
            fetched || !ours
        };

        let mut streams: Vec<Stream> = Vec::with_capacity(streams_wanted);
        let mut gates = Vec::with_capacity(streams_wanted);
        let mut replay_nexts = Vec::with_capacity(streams_wanted);
        let mut replayed = 0usize;

        for shared_log in logs.iter() {
            // A replica's source is named for the node it follows, and this
            // is not cosmetic. The shards of an index share one log and each
            // shard's writer advances its fence over every record in it,
            // applying only its own. If a replica's writer resumed against
            // *this* node's log, the records of the shards this node is
            // primary for would advance that fence -- to offsets in a
            // different log's numbering -- and the primary's next push would
            // land as a duplicate or a gap depending on which log had got
            // further. Two names, two offset sequences, no overlap.
            let local_name = shared_log.source_name.clone();
            let source_name = match following {
                Following::Nobody => local_name,
                Following::Peer(primary) => {
                    format!("{PEER_SOURCE_PREFIX}{primary}:{local_name}")
                }
                // No node in the name: a shard read out of a bucket does
                // not care which node filled it, and naming one would make
                // the checkpoint key change the moment leadership moved,
                // which would read as "start again from nothing".
                Following::Object => format!("{OBJECT_SOURCE_PREFIX}{local_name}"),
            };
            let mut resume_from = wagon_snapshot::resume_offset(checkpoint.as_ref(), &source_name);
            if becomes_leader {
                // Everything here came from the last leader. What this node's
                // log has for the shard is older.
                if let WriteLog::Local(wal) = &shared_log.log {
                    resume_from = resume_from.max(wal.next_offset());
                }
            }

            let shared = shared_log.clone();
            let log = &shared.log;

            let sink = Arc::new(EngineSink::new(index.clone(), docs.clone()));
            let writer = Arc::new(Writer::new(
                WriterConfig {
                    index_name: name.clone(),
                    source_name: source_name.clone(),
                    commit_interval: Duration::from_millis(schema.commit_interval_ms),
                    resume_from,
                },
                sink.clone(),
                counters.clone(),
                docs.clone(),
            ));

            // (4) Replay this stream's tail.
            // The cursor advances by the log's own offsets, never by how many
            // events were applied. `apply_batch` skips anything the snapshot
            // already covers, so those two numbers differ exactly when a replay
            // overlaps a checkpoint -- which is every replay -- and using the
            // applied count would re-read the same records forever.
            //
            // A replica has nothing to replay: its events are in the
            // primary's log, not this one. It resumes at the checkpoint and
            // waits to be pushed the rest.
            let mut replay_next = resume_from;
            if !following.is_follower() {
                loop {
                    let batch = log.read_from(&source_name, replay_next, 1024)?;
                    let Some(last) = batch.last() else { break };
                    replay_next = last.offset + 1;
                    replayed += writer.apply_batch(&batch)?;
                }
            }
            // Applying is not the same as being searchable: the writer holds its
            // commit until the cadence says otherwise. Without this the replayed
            // tail is in the index and findable by nothing, which looks exactly
            // like losing it.
            writer.commit_now()?;
            // From here the store and the index move together, so a write can
            // trust the store's verdict on whether the index holds a
            // document.
            //
            // A replica never gets here. Its index is on disk and its
            // document store is empty, and it has no log of its own to
            // replay to reconcile the two -- so the only thing that tells it
            // which documents it already holds is the index itself. It
            // therefore stays in the idempotent mode a primary uses while
            // replaying: every applied document is deleted by id before it
            // is added, so an event the primary sends twice leaves one copy
            // rather than two.
            //
            // The primary does re-send. Its idea of where a replica is up to
            // is a guess corrected by the replica's ack, and after a restart
            // the replica honestly answers "offset 0" until a snapshot gives
            // it a checkpoint -- so the whole log comes back over events it
            // already has. Paying a delete per replicated write is what
            // makes that safe instead of doubling the index.
            // Nor does a shard read out of a bucket: a generation is
            // restored whole over the shard's directories, so what the
            // index holds and what the store holds are whatever the leader
            // had, and the idempotent mode costs nothing because no event
            // is ever applied to it one at a time.
            if !following.is_follower() {
                sink.done_replaying();
            }
            // Releasing the log is deliberately *not* done here any more.
            // The log is shared, so a segment this shard has snapshotted past
            // may still hold records another shard has not. Only the index as
            // a whole knows the minimum, so `release_shared_logs` does it once
            // every shard is open.

            gates.push(writer.gate());
            replay_nexts.push(replay_next);
            streams.push(Stream { shared, writer });
        }

        recovered.replayed += replayed;
        if replayed > 0 {
            tracing::info!(index = %name, replayed, streams = streams_wanted, "replayed log tails");
        }

        // Every stream's sink is the same index and the same stores, so any
        // one of them describes what a snapshot must persist. The gates are
        // all of them, because a snapshot is only consistent while every
        // writer is held between events.
        let snapshot_sink = Arc::new(EngineSink::new(index.clone(), docs.clone()));
        let snapshotter = Arc::new(snapshotter.with_stores(SnapshotStores {
            index: snapshot_sink,
            counters: counters.clone(),
            docs: docs.clone(),
            gates,
        }));

        let scheduler = self
            .opts
            .snapshot_interval
            // Not for a shard read out of a bucket. A snapshot of it would be
            // newer than the generation it was made from and be what the next
            // open restores, in place of the generation fetched meanwhile.
            .filter(|_| *following != Following::Object)
            .map(|every| SnapshotScheduler::start(snapshotter.clone(), every));

        // A follower keeps reading after the boot replay above; a leader does
        // not, because it already has every event it appended. Two paths to
        // the same state would be one path too many.
        let follower: Vec<follower::Follower> = if self.opts.role == Role::Follower {
            streams
                .iter()
                .zip(replay_nexts)
                .map(|(stream, from)| {
                    follower::Follower::start(
                        name.clone(),
                        stream.shared.source_name.clone(),
                        stream.shared.log.clone(),
                        stream.writer.clone(),
                        from,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };

        let lineage = wagon_core::fsutil::read_json(&dir.join(LINEAGE_FILE)).unwrap_or_else(|e| {
            // Copies of it are made again, which is what not knowing costs.
            tracing::warn!(shard = %name, error = %e, "this shard's history has no name");
            None
        });
        let ctx = Arc::new(IndexCtx {
            name,
            dir,
            schema: Arc::new(schema),
            index,
            counters,
            docs,
            streams,
            snapshotter,
            follower: Mutex::new(follower),
            scheduler: Mutex::new(scheduler),
            lineage: parking_lot::Mutex::new(lineage),
        });
        if becomes_leader {
            ctx.snapshot_for_a_new_leader()?;
        } else if was_copy && !following.is_follower() {
            wagon_core::fsutil::remove_file(&ctx.dir.join(COPY_FILE))?;
        }
        Ok(ctx)
    }

    /// Query-compilation context for one request: one reader, one counter
    /// snapshot, the request's params and a `now_ms` fixed for the whole request.
    /// Run one search against a reader the caller chose.
    ///
    /// [`Engine::search`] takes a reader for the request and drops it after.
    /// A scroll instead keeps one reader for its whole walk, so every page sees
    /// the documents that existed when the scroll began; that is the only
    /// reason this is separate from `search`.
    /// A search with no routing key, which has to ask every shard and merge.
    ///
    /// Two things make this more than a loop. The first is scoring: each shard
    /// is told the collection statistics of all of them, so a term is weighed
    /// against the whole corpus and scores from different shards can be
    /// compared at all. Without it the merge would order results by numbers
    /// computed on different scales.
    ///
    /// The second is what this refuses. Aggregations, collapsing and cursors
    /// cannot be merged correctly from finished per-shard results -- an
    /// average has lost its count, terms buckets have lost the tail each shard
    /// trimmed, a collapse can return one group twice, and a cursor describes
    /// a position in one reader. Each of those could be made to return a
    /// plausible number, and a plausible wrong number is worse here than an
    /// error, because nothing downstream can tell it is wrong. They work on a
    /// routed search, and the error says so.
    fn search_scattered(
        &self,
        shards: &Arc<Shards>,
        req: &SearchRequest,
        deadline: Option<Instant>,
    ) -> Result<SearchResponse> {
        shards.require_whole_index("a search without a routing key")?;
        let LocalSearch {
            response: mut out,
            agg_fruits,
        } = self.search_local_partial(shards, req, None, None, deadline)?;
        if let Some(fruits) = agg_fruits {
            out.aggs = wagon_collect::AggsPlan::for_merge(&req.aggs, &shards.schema)?
                .merge(vec![fruits])?;
        }
        // Every shard is here, so the partial answer is the whole answer and
        // the paging can be applied now.
        out.hits = out.hits.into_iter().skip(req.from).take(req.size).collect();
        Ok(out)
    }

    /// Search the shards of this index that are on this node, and return the
    /// best `from + size` of them without applying `from`.
    ///
    /// Partial on purpose. When the index spans nodes the coordinator merges
    /// these answers and does the paging once, over all of them; skipping
    /// `from` here would skip a different `from` on every node. When the
    /// whole index is here, [`Self::search_scattered`] does the skip itself.
    ///
    /// `stats` are the cluster's summed collection statistics. With them,
    /// every node scores against the same numbers and the scores can be
    /// compared; without them each node scores against what it holds, which
    /// is Elasticsearch's `query_then_fetch` and is wrong in the way
    /// described in [`wagon_core::stats`].
    fn search_local_partial(
        &self,
        shards: &Arc<Shards>,
        req: &SearchRequest,
        stats: Option<&ClusterStats>,
        only: Option<&[usize]>,
        deadline: Option<Instant>,
    ) -> Result<LocalSearch> {
        let unsupported = |what: &str| -> WagonError {
            WagonError::BadRequest(format!(
                "{what} needs a single shard: pass `routing` so index `{}` can answer from \
                 one of its {} shards, because merging {what} across shards cannot be done \
                 correctly from each shard's finished results",
                shards.schema.name,
                shards.all().len()
            ))
        };
        if req.collapse.is_some() {
            return Err(unsupported("collapse"));
        }
        if req.cursor.is_some() {
            return Err(unsupported("a cursor"));
        }
        req.check_search_after(&shards.schema)?;

        let started = Instant::now();
        let chosen = shards.chosen(only)?;
        let readers: Vec<_> = chosen.iter().map(|ctx| ctx.index.reader()).collect();
        let local = SummedStats {
            searchers: readers.iter().map(|r| r.searcher().clone()).collect(),
        };
        let stats: Arc<dyn tantivy::query::Bm25StatisticsProvider + Send + Sync> = match stats {
            None => Arc::new(local),
            Some(supplied) => Arc::new(ServedStats {
                supplied: supplied.clone(),
                local,
            }),
        };

        // Every shard must offer its best `from + size`, because the global
        // top `size` after `from` could all come from one of them.
        let want = req.from.saturating_add(req.size);
        let mut per_shard = req.clone();
        per_shard.from = 0;
        per_shard.size = want;

        let mut hits: Vec<Hit> = Vec::new();
        let mut total = 0usize;
        let mut timed_out = false;
        // Aggregations are collected per shard but rendered once, over every
        // shard's fruits together. Rendering per shard and merging the JSON
        // would be wrong: `terms` has been cut to `size` by then, and a
        // bucket outside one shard's cut can still belong in the global
        // answer. The fruits are uncut, so merging them is exact -- Wagon
        // does not trade accuracy for the fan-out here.
        let want_aggs = !per_shard.aggs.is_empty();
        let mut plan: Option<Arc<wagon_collect::AggsPlan>> = None;
        // The same on every node that is asked, so a merge across nodes is a
        // merge across more shards and nothing else.
        let mut fruits: Vec<wagon_collect::AggFruits> = Vec::new();
        for (ctx, reader) in chosen.iter().zip(&readers) {
            let got = self.search_on_outcome(
                ctx,
                reader,
                &per_shard,
                deadline,
                Some(Arc::clone(&stats)),
                want_aggs,
            )?;
            total += got.response.total;
            timed_out |= got.response.timed_out;
            hits.extend(got.response.hits);
            if let Some((p, f)) = got.agg_parts {
                let mut shard = p.combine(f);
                self.fill_fruit_sources(ctx, reader, &mut shard, req)?;
                fruits.push(shard);
                plan.get_or_insert(p);
            }
        }

        let agg_fruits = match (want_aggs, plan) {
            (false, _) => None,
            (true, Some(plan)) => Some(plan.combine(fruits)),
            // Every shard took a path that does not collect fruits -- today
            // that is a streaming index, which aggregates over the documents
            // it reads rather than over fast fields.
            (true, None) => return Err(unsupported("aggregations")),
        };

        // Scores are comparable because every shard used the same statistics.
        // The id breaks ties so that two runs over the same data agree, which
        // a float comparison alone would not guarantee across shards.
        let order = crate::engine::merge_order(req);
        hits.sort_by(|a, b| crate::mem::search::compare_hits(a, b, order));
        hits.truncate(want);

        Ok(LocalSearch {
            response: SearchResponse {
                took_ms: started.elapsed().as_millis() as u64,
                total,
                timed_out,
                hits,
                aggs: BTreeMap::new(),
                cursor: None,
            },
            agg_fruits,
        })
    }

    /// Give every `top_hits` document its body while its shard is known.
    fn fill_fruit_sources(
        &self,
        ctx: &IndexCtx,
        reader: &wagon_index::IndexReader,
        fruits: &mut wagon_collect::AggFruits,
        req: &SearchRequest,
    ) -> Result<()> {
        let mut hits = fruits.top_hits_mut();
        if hits.is_empty() {
            return Ok(());
        }
        let ids: Vec<DocId> = hits.iter().map(|h| DocId::from(h.id.clone())).collect();
        for (hit, record) in hits.iter_mut().zip(bodies_found_by(ctx, reader, &ids)?) {
            hit.source = record.and_then(|(_, json)| {
                serde_json::to_value(project(json, &req.source, &req.source_exclude)).ok()
            });
        }
        Ok(())
    }

    /// The collection statistics of this node's shards, for the terms this
    /// query names.
    ///
    /// Only the terms a query can name up front. A `fuzzy`, `regexp`,
    /// `prefix` or `wildcard` query finds its terms by walking each
    /// segment's dictionary at execution time, so there is nothing to report
    /// here and those terms fall back to local statistics -- see
    /// [`ServedStats`].
    fn local_term_stats(
        &self,
        shards: &Arc<Shards>,
        req: &SearchRequest,
        only: Option<&[usize]>,
    ) -> Result<ClusterStats> {
        use tantivy::query::Bm25StatisticsProvider as _;
        let mut out = ClusterStats::default();
        let here = shards.chosen(only)?;
        let Some(first) = here.first() else {
            return Ok(out);
        };

        let reader = first.index.reader();
        let counters = first.counters.snapshot();
        let qctx = self.query_ctx(&reader, counters, &req.params, now_ms());
        let compiled = wagon_query::compile(&req.query, &qctx)?;

        let mut terms: Vec<tantivy::Term> = Vec::new();
        use tantivy::query::Query as _;
        compiled.query_terms(&mut |term, _| {
            terms.push(term.clone());
        });

        let searchers: Vec<tantivy::Searcher> = here
            .iter()
            .map(|ctx| ctx.index.reader().searcher().clone())
            .collect();

        for searcher in &searchers {
            out.total_docs = out.total_docs.saturating_add(
                searcher
                    .total_num_docs()
                    .map_err(|e| WagonError::Internal(format!("counting documents: {e}")))?,
            );
        }

        let mut fields: Vec<tantivy::schema::Field> = terms.iter().map(|t| t.field()).collect();
        fields.sort_by_key(|f| f.field_id());
        fields.dedup();
        for field in fields {
            let mut total = 0u64;
            for searcher in &searchers {
                total = total.saturating_add(
                    searcher
                        .total_num_tokens(field)
                        .map_err(|e| WagonError::Internal(format!("counting tokens: {e}")))?,
                );
            }
            out.field_tokens.insert(field.field_id(), total);
        }

        for term in &terms {
            let mut freq = 0u64;
            for searcher in &searchers {
                freq = freq.saturating_add(
                    searcher
                        .doc_freq(term)
                        .map_err(|e| WagonError::Internal(format!("reading doc_freq: {e}")))?,
                );
            }
            out.doc_freq.insert(term_key(term), freq);
        }
        Ok(out)
    }

    fn search_on(
        &self,
        ctx: &Arc<IndexCtx>,
        reader: &wagon_index::IndexReader,
        req: &SearchRequest,
        deadline: Option<Instant>,
    ) -> Result<SearchResponse> {
        self.search_on_with(ctx, reader, req, deadline, None)
    }

    /// [`Self::search_on`], optionally scoring against statistics that are not
    /// this reader's own. See [`Self::search_scattered`].
    fn search_on_with(
        &self,
        ctx: &Arc<IndexCtx>,
        reader: &wagon_index::IndexReader,
        req: &SearchRequest,
        deadline: Option<Instant>,
        stats: Option<Arc<dyn tantivy::query::Bm25StatisticsProvider + Send + Sync>>,
    ) -> Result<SearchResponse> {
        Ok(self
            .search_on_outcome(ctx, reader, req, deadline, stats, false)?
            .response)
    }

    /// [`Self::search_on_with`], optionally keeping the aggregation fruits
    /// unrendered so a caller can merge them across shards.
    fn search_on_outcome(
        &self,
        ctx: &Arc<IndexCtx>,
        reader: &wagon_index::IndexReader,
        req: &SearchRequest,
        deadline: Option<Instant>,
        stats: Option<Arc<dyn tantivy::query::Bm25StatisticsProvider + Send + Sync>>,
        defer_aggs: bool,
    ) -> Result<wagon_collect::SearchOutcome> {
        crate::engine::refuse_unresolved_post_filter(req)?;

        // Before the query is compiled, not after: on a streaming index
        // most fields have no postings, and compiling a clause against one
        // fails with "field is not indexed" -- which is true, and is the
        // whole point, and is not an error here.
        if let Some(key) = ctx.schema.streaming_key() {
            return Ok(wagon_collect::SearchOutcome {
                response: self.search_streaming(ctx, req, key, deadline)?,
                agg_parts: None,
            });
        }

        let counters = ctx.counters.snapshot();
        let now = now_ms();
        let qctx = self.query_ctx(reader, counters.clone(), &req.params, now);
        let compiled = wagon_query::compile(&req.query, &qctx)?;

        // The route layer resolved `timeout_ms` (or the server default) to an
        // instant; `wagon-collect` wants a budget, so turn it back into one.
        let mut req = req.clone();
        if let Some(deadline) = deadline {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            req.timeout_ms = Some(req.timeout_ms.unwrap_or(u64::MAX).min(remaining.max(1)));
        }

        let mut sctx = SearchCtx::new(reader, &self.cursor_key)
            .with_counters(Arc::new(counters) as Arc<dyn CounterView>);
        if let Some(stats) = stats {
            sctx = sctx.with_statistics(stats);
        }
        sctx.now_ms = now;
        if defer_aggs {
            sctx = sctx.with_deferred_aggs();
        }

        // `search_with` rather than `search`: a `filter` aggregation's query
        // is compiled through `wagon-query`, which `wagon-collect` cannot reach.
        // Everything else -- collectors, ordering, collapse, deadlines,
        // cursors, and the supplied collection statistics -- is its own.
        let make_filter = |q: &wagon_core::Query, _env: &wagon_collect::EvalEnv| {
            let compiled = wagon_query::compile(q, &qctx)?;
            Ok(
                Arc::new(wagon_collect::TantivyQueryPredicate::new(Arc::from(
                    compiled,
                ))) as Arc<dyn wagon_collect::PredicateFactory>,
            )
        };
        let mut outcome =
            wagon_collect::search_outcome(&sctx, &req, compiled.as_ref(), Some(&make_filter))?;
        // `wagon-collect` does not fetch `_source`: the document store is
        // immediately consistent and the index is not, so it is filled here.
        self.fill_source(
            ctx,
            reader,
            &mut outcome.response.hits,
            &req.source,
            &req.source_exclude,
        )?;
        // The same for documents a `top_hits` aggregation returned. It goes
        // through `bodies_found_by` rather than the plain store read, so a
        // capped store rebuilds the body from the index exactly as the hit
        // path does -- the bug this codebase keeps repeating is a second read
        // path that forgot the fallback.
        crate::agg_source::fill_top_hits_source(&mut outcome.response.aggs, &|ids| {
            Ok(bodies_found_by(ctx, reader, ids)?
                .into_iter()
                .map(|r| {
                    r.and_then(|(_, json)| {
                        serde_json::to_value(project(json, &req.source, &req.source_exclude)).ok()
                    })
                })
                .collect())
        })?;
        if let Some(h) = &req.highlight {
            self.fill_highlight(
                ctx,
                reader,
                &qctx,
                &req.query,
                h,
                &mut outcome.response.hits,
            )?;
        }
        Ok(outcome)
    }

    /// Search a streaming index: find the slice through the one posting list
    /// it kept, then read its documents.
    ///
    /// The point of a streaming index is that the text was never inverted, so
    /// the usual path -- compile the query to postings and let Tantivy
    /// intersect them -- would match nothing and report that as an empty
    /// result, which is the worst way to be wrong. Instead:
    ///
    /// 1. the filter on the streaming key compiles to postings, because that
    ///    is the one field still indexed, and that is the slice;
    /// 2. every document in the slice is read and the **whole** query is
    ///    evaluated against it, by the same matcher the in-memory engine
    ///    uses, so a query means the same thing in both modes -- which is
    ///    what keeps this from being a trap;
    /// 3. sorting, paging and aggregation happen over the survivors, through
    ///    the same functions, for the same reason.
    ///
    /// Scores are 1.0 for a match: there are no postings for the text, so
    /// there is no document frequency and no BM25. A sort key or a ranking
    /// expression still works exactly as it does anywhere else.
    fn search_streaming(
        &self,
        ctx: &IndexCtx,
        req: &SearchRequest,
        key_field: &str,
        deadline: Option<Instant>,
    ) -> Result<SearchResponse> {
        let started = Instant::now();
        let schema = &ctx.schema;
        let key_query = streaming_slice(&req.query, key_field).ok_or_else(|| {
            WagonError::Query(format!(
                "index `{}` is a streaming index: a query must carry a `term` on \
                 `{key_field}` so the engine knows which slice to read. Without one \
                 the only honest answer is to read every document in the index, \
                 which is the cost streaming mode exists to avoid.",
                schema.name
            ))
        })?;

        let reader = ctx.index.reader();
        let counters = ctx.counters.snapshot_view();
        let now = now_ms();
        let qctx = self.query_ctx(&reader, ctx.counters.snapshot(), &req.params, now);
        let compiled = wagon_query::compile(&key_query, &qctx)?;

        // Every document of the slice, not the best k of it: the real query
        // has not been applied yet, so cutting here would cut the wrong ones.
        let searcher = reader.searcher();
        let addresses = searcher
            .search(compiled.as_ref(), &tantivy::collector::DocSetCollector)
            .map_err(|e| WagonError::Internal(format!("streaming slice: {e}")))?;

        // Built exactly as the in-memory engine builds them, from the same
        // schema, because the whole claim of this path is that a query means
        // the same thing in both.
        let defaults: BTreeMap<String, Value> = schema
            .counters
            .iter()
            .filter_map(|c| c.default.map(|d| (c.name.clone(), Value::F64(d))))
            .collect();
        let exprs = crate::exprs::WagonExprEngine::new();
        let matcher = crate::mem::search::Matcher {
            counters: counters.as_ref(),
            counter_defaults: &defaults,
            params: &req.params,
            now_ms: now,
            exprs: &exprs,
        };

        let mut timed_out = false;
        let mut matched: Vec<(wagon_core::doc::Document, f32)> = Vec::new();
        for (seen, address) in addresses.into_iter().enumerate() {
            // A slice that turns out to be enormous is this mode's failure
            // case, so the deadline is checked while reading it rather than
            // only once it is read.
            if seen % 64 == 0 {
                if let Some(d) = deadline {
                    if Instant::now() >= d {
                        timed_out = true;
                        break;
                    }
                }
            }
            let doc = reader.document_at(address)?;
            if let Some(score) = matcher.score(&doc, &req.query)? {
                matched.push((doc, score));
            }
        }

        let borrowed: Vec<(&wagon_core::doc::Document, f32)> =
            matched.iter().map(|(d, s)| (d, *s)).collect();
        let mut hits: Vec<Hit> = Vec::with_capacity(matched.len());
        for (doc, score) in &borrowed {
            let mut sort_values = Vec::with_capacity(req.sort.len());
            for key in &req.sort {
                sort_values.push(matcher.sort_value(doc, key, *score)?);
            }
            hits.push(Hit {
                id: doc.id.clone(),
                score: *score,
                source: Some(crate::mem::project(
                    doc,
                    &req.source,
                    &req.source_exclude,
                    &ctx.schema,
                )),
                sort_values,
                inner_hits: Vec::new(),
                highlight: Default::default(),
            });
        }
        hits.sort_by(|a, b| crate::mem::search::compare_hits(a, b, &req.sort));

        let total = hits.len();
        if !req.search_after.is_empty() {
            req.check_search_after(schema)?;
            hits.retain(|h| crate::mem::search::is_after(h, &req.search_after, &req.sort));
        }
        let page: Vec<Hit> = hits.into_iter().skip(req.from).take(req.size).collect();

        let mut aggs = BTreeMap::new();
        for (name, agg) in &req.aggs {
            aggs.insert(
                name.clone(),
                crate::mem::search::aggregate(name, agg, &borrowed, &matcher)?,
            );
        }

        Ok(SearchResponse {
            took_ms: started.elapsed().as_millis() as u64,
            total,
            timed_out,
            hits: page,
            aggs,
            cursor: None,
        })
    }

    fn query_ctx(
        &self,
        reader: &wagon_index::IndexReader,
        counters: wagon_counters::CounterSnapshot,
        params: &BTreeMap<String, Value>,
        now_ms: i64,
    ) -> QueryCtx {
        QueryCtx::from_reader(reader)
            .with_params(Arc::new(params.clone()))
            .with_counters(Counters::Snapshot(counters))
            .with_now_ms(now_ms)
    }

    /// Mark the matching fragment of each highlighted field on every hit.
    ///
    /// Reads the field's text from the document store rather than from the
    /// hit's `_source`, because `_source` may have been projected away by
    /// `"_source": false` or a field list -- and a caller who asks for a
    /// highlight and no source wants the fragment, not nothing.
    ///
    /// The query is analysed once per field here, not once per hit: the terms
    /// depend only on the query, and a page of hits would otherwise re-run
    /// the analyzer for every one of them.
    fn fill_highlight(
        &self,
        ctx: &IndexCtx,
        reader: &wagon_index::IndexReader,
        qctx: &wagon_query::QueryCtx,
        query: &wagon_core::Query,
        spec: &wagon_core::search::Highlight,
        hits: &mut [Hit],
    ) -> Result<()> {
        if hits.is_empty() || spec.fields.is_empty() {
            return Ok(());
        }
        let mut per_field = Vec::with_capacity(spec.fields.len());
        for (name, f) in &spec.fields {
            let terms = wagon_query::highlight::terms_for(qctx, name, query)?;
            if terms.is_empty() {
                continue;
            }
            let size = f
                .fragment_size
                .unwrap_or(wagon_query::DEFAULT_FRAGMENT_SIZE);
            per_field.push((name.clone(), terms, size));
        }
        if per_field.is_empty() {
            return Ok(());
        }

        let ids: Vec<DocId> = hits.iter().map(|h| h.id.clone()).collect();
        for (hit, record) in hits.iter_mut().zip(bodies_found_by(ctx, reader, &ids)?) {
            let Some((_, json)) = record else { continue };
            for (name, terms, size) in &per_field {
                let Some(text) = json.get(name).and_then(|v| v.as_str()) else {
                    continue;
                };
                if let Some(frag) = wagon_query::highlight::highlight(
                    qctx,
                    name,
                    terms,
                    text,
                    *size,
                    &spec.pre_tag,
                    &spec.post_tag,
                )? {
                    hit.highlight.insert(name.clone(), vec![frag]);
                }
            }
        }
        Ok(())
    }

    /// Fill `_source` on every hit, and on inner hits, from the document store.
    fn fill_source(
        &self,
        ctx: &IndexCtx,
        reader: &wagon_index::IndexReader,
        hits: &mut [Hit],
        fields: &[String],
        exclude: &[String],
    ) -> Result<()> {
        if hits.is_empty() {
            return Ok(());
        }
        let ids: Vec<DocId> = hits.iter().map(|h| h.id.clone()).collect();
        for (hit, record) in hits.iter_mut().zip(bodies_found_by(ctx, reader, &ids)?) {
            hit.source = record.map(|(_, json)| project(json, fields, exclude));
            if !hit.inner_hits.is_empty() {
                self.fill_source(ctx, reader, &mut hit.inner_hits, fields, exclude)?;
            }
        }
        Ok(())
    }
}

/// True when a snapshot restore has put store files in `dir`. An empty or
/// absent directory means a cold start for that store.
fn has_files(dir: &Path) -> bool {
    dir.is_dir()
        && std::fs::read_dir(dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false)
}

/// `_source` projection: the stored body, narrowed to `fields` when the
/// request named any.
///
/// Nothing is filtered out. This used to drop the field literally called
/// `"id"`, which was wrong twice over. On an index keyed on `sku` it swallowed
/// an ordinary field named `id` -- written, acknowledged, stored whole, and
/// then missing from every search response with nothing to say so. And on
/// every index it made search disagree with `GET /{index}/_doc/{id}`, which
/// returns the body verbatim: the same document had two different `_source`
/// values depending on how it was fetched, and the search one matched neither
/// the get nor Elasticsearch.
fn project(
    json: serde_json::Value,
    fields: &[String],
    exclude: &[String],
) -> BTreeMap<String, Value> {
    use wagon_core::names::covers;
    let serde_json::Value::Object(map) = json else {
        return BTreeMap::new();
    };
    map.into_iter()
        .filter(|(k, _)| fields.is_empty() || fields.iter().any(|f| covers(f, k)))
        // After the narrowing, as in Elasticsearch: a field named in both
        // `includes` and `excludes` is left out.
        .filter(|(k, _)| !exclude.iter().any(|e| covers(e, k)))
        .map(|(k, v)| (k, serde_json::from_value(v).unwrap_or(Value::Null)))
        .collect()
}

#[cfg(test)]
mod project_tests {
    use super::*;

    fn doc() -> serde_json::Value {
        serde_json::json!({"sku": "SKU-1", "id": "external-42", "name": "Red Shoe"})
    }

    fn keys(m: &BTreeMap<String, Value>) -> Vec<&str> {
        m.keys().map(String::as_str).collect()
    }

    #[test]
    fn the_stored_body_comes_back_whole() {
        // Including the id field. `GET /{index}/_doc/{id}` has always returned
        // the body verbatim; search dropped a field and so answered a
        // different `_source` for the same document.
        let out = project(doc(), &[], &[]);
        assert_eq!(keys(&out), vec!["id", "name", "sku"]);
    }

    #[test]
    fn an_ordinary_field_called_id_survives_on_an_index_keyed_on_something_else() {
        // The regression this started from: `id` here is not the document id
        // -- `sku` is -- so it is an ordinary field carrying an external
        // identifier, and it used to vanish from every search result.
        let out = project(doc(), &[], &[]);
        assert_eq!(
            out.get("id"),
            Some(&Value::Str("external-42".into())),
            "the external id was swallowed: {out:?}"
        );
    }

    #[test]
    fn a_named_field_list_narrows_to_exactly_what_was_asked_for() {
        let out = project(doc(), &["name".to_string(), "sku".to_string()], &[]);
        assert_eq!(keys(&out), vec!["name", "sku"]);

        // A field the document does not have is simply absent, not null.
        let out = project(doc(), &["name".to_string(), "nope".to_string()], &[]);
        assert_eq!(keys(&out), vec!["name"]);
    }

    #[test]
    fn excludes_removes_a_field_that_was_asked_to_be_left_out() {
        let out = project(doc(), &[], &["id".to_string()]);
        assert_eq!(keys(&out), vec!["name", "sku"]);
    }

    #[test]
    fn excludes_wins_over_includes_for_a_field_named_in_both() {
        // Elasticsearch narrows first and then removes, so a field in both
        // lists is left out. Returning it instead would mean a caller who
        // explicitly excluded something got it anyway.
        let out = project(
            doc(),
            &["name".to_string(), "sku".to_string()],
            &["sku".to_string()],
        );
        assert_eq!(keys(&out), vec!["name"]);
    }

    #[test]
    fn excluding_a_field_the_document_does_not_have_changes_nothing() {
        let out = project(doc(), &[], &["nope".to_string()]);
        assert_eq!(keys(&out), vec!["id", "name", "sku"]);
    }

    #[test]
    fn a_stored_body_that_is_not_an_object_projects_to_nothing_rather_than_panicking() {
        assert!(project(serde_json::json!([1, 2]), &[], &[]).is_empty());
        assert!(project(serde_json::Value::Null, &[], &[]).is_empty());
    }
}

/// The analyzer a field is indexed with, by name.
fn analyzer_for(schema: &IndexSchema, field: &str) -> Result<String> {
    let def = schema
        .field(field)
        .ok_or_else(|| WagonError::BadRequest(format!("no such field: {field}")))?;
    match &def.ftype {
        FieldType::Text { analyzer, .. } => Ok(analyzer.clone()),
        FieldType::Keyword { lowercase: true } => Ok(wagon_analysis::KEYWORD_LOWER.to_string()),
        FieldType::Keyword { .. } => Ok(wagon_analysis::KEYWORD.to_string()),
        _ => Err(WagonError::BadRequest(format!(
            "field {field} is not analyzed"
        ))),
    }
}

fn query_kind(q: &Query) -> &'static str {
    match q {
        Query::MatchAll => "match_all",
        Query::MatchNone => "match_none",
        Query::Knn { .. } => "knn",
        Query::Term { .. } => "term",
        Query::Terms { .. } => "terms",
        Query::Range { .. } => "range",
        Query::Exists { .. } => "exists",
        Query::Match { .. } => "match",
        Query::MultiMatch { .. } => "multi_match",
        Query::Phrase { .. } => "phrase",
        Query::PhrasePrefix { .. } => "phrase_prefix",
        Query::MatchBoolPrefix { .. } => "match_bool_prefix",
        Query::DisMax { .. } => "dis_max",
        Query::Prefix { .. } => "prefix",
        Query::Fuzzy { .. } => "fuzzy",
        Query::Regexp { .. } => "regexp",
        Query::Wildcard { .. } => "wildcard",
        Query::Bool { .. } => "bool",
        Query::ConstScore { .. } => "const_score",
        Query::Boost { .. } => "boost",
        Query::ScriptScore { .. } => "script_score",
        Query::ScriptFilter { .. } => "script_filter",
    }
}

fn now_ms() -> i64 {
    wagon_ingest::now_ms()
}

impl Engine for TantivyEngine {
    fn leadership(&self) -> Leadership {
        TantivyEngine::leadership(self)
    }

    fn promote(&self) -> Result<Leadership> {
        TantivyEngine::promote(self)
    }

    fn demote(&self) -> Result<Leadership> {
        TantivyEngine::demote(self)
    }

    fn ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    fn list_indices(&self) -> Result<Vec<String>> {
        // An index that is being opened again is there, and whoever asks for it
        // waits. Left out, it was left out of what a promotion takes over, and
        // of what a `_bulk` over several indices sends to the copies.
        //
        // In this order: a reopen says so before it takes the index out, and
        // puts it back before it says it has finished.
        let reopening = self.reopening.lock();
        let mut names: Vec<String> = self.indices.read().keys().cloned().collect();
        let away = reopening.iter().filter(|(_, failed)| failed.is_none());
        names.extend(away.map(|(name, _)| name.clone()));
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn create_index(&self, mut schema: IndexSchema) -> Result<Created> {
        let _changing = self.schema_change.lock();
        if let Some(existing) = self.schemas.try_get(&schema.name) {
            schema.placement_version = existing.placement_version;
            return if *existing == schema {
                Ok(Created::AlreadyIdentical)
            } else {
                Err(WagonError::AlreadyExists(format!(
                    "index {} exists with a different schema",
                    schema.name
                )))
            };
        }
        // A streaming index keeps one posting list; everything else is
        // stored and not inverted. Applied before the schema is written, so
        // what `GET /index` hands back is what was actually built.
        let mut schema = schema;
        schema.apply_streaming();
        // Validates and writes `schemas/{name}.json`. Index creation is not an
        // event on the log, so the schema is the thing read back at boot.
        let stored = self.schemas.create(schema)?;
        let mut recovered = Recovered::default();
        let ctx = match self.open_shards(IndexSchema::clone(&stored), &mut recovered) {
            Ok(ctx) => ctx,
            Err(e) => {
                let _ = self.schemas.delete(&stored.name);
                return Err(e);
            }
        };
        for led in ctx.led().iter().filter(|_| stored.shard_nodes.is_some()) {
            use wagon_core::store::Snapshotter as _;
            // A backup or a moved shard was put here to be opened.
            led.begin_lineage(led.snapshotter.list()?.is_empty())?;
        }
        self.indices.write().insert(stored.name.clone(), ctx);
        Ok(Created::Yes)
    }

    /// Add fields to an index, rebuilding it from the documents it holds.
    ///
    /// Only the inverted index is rebuilt: it is the part that cannot answer
    /// questions about a field it was not built with. The counters, the
    /// documents, their versions and the position in the log are the same
    /// before and after. The new index is published as a snapshot carrying
    /// all of them, and the index is then opened from it, as a restart would.
    ///
    /// Writes wait while this runs, because one that landed behind the rebuild
    /// would be in the old index only. Searches do not.
    fn add_fields(&self, index: &str, fields: Vec<wagon_core::schema::FieldDef>) -> Result<()> {
        // One at a time, each starting from the schema the last one left.
        // Many documents can arrive together carrying the same new field.
        let _changing = self.schema_change.lock();
        // Still one shard only: every shard would have to be rebuilt, and all
        // of them published together or not at all.
        let shards = self.shards(index)?;
        let ctx = shards.sole("adding fields to an index")?;
        if ctx.follows_anyone() {
            // Its leader would never hear of them, and would go on sending
            // documents written under other fields.
            return Err(WagonError::NotLeader(format!(
                "this node keeps a copy of index `{index}`, and fields are added where it is led"
            )));
        }
        let current = IndexSchema::clone(&ctx.schema);

        // Work out what is genuinely new. Re-declaring a field exactly as it
        // stands is a no-op, so a caller may ask without checking; re-declaring
        // it differently is refused, because the documents already written mean
        // the old thing.
        let mut additions: Vec<wagon_core::schema::FieldDef> = Vec::new();
        for f in fields {
            let known = current
                .fields
                .iter()
                .chain(&additions)
                .find(|e| e.name == f.name);
            match known {
                Some(existing) if *existing == f => continue,
                Some(_) => {
                    return Err(WagonError::BadRequest(format!(
                        "field `{}` already exists in index `{index}` with a different definition. Changing what a field means for documents already written would be a guess about what they hold; create a new index and load it instead",
                        f.name
                    )))
                }
                None => additions.push(f),
            }
        }
        if additions.is_empty() {
            return Ok(());
        }
        let mut next = current;
        next.fields.extend(additions);
        wagon_schema::validate(&next)?;
        self.rebuild_under(index, &shards, next)
    }

    fn follow_fields(
        &self,
        index: &str,
        from_node: &str,
        fields: Vec<wagon_core::schema::FieldDef>,
    ) -> Result<()> {
        let _changing = self.schema_change.lock();
        let shards = self.shards(index)?;
        let ctx = shards.sole("following the fields of an index")?;
        if !ctx.follows_peer() || shards.primary_of(0) != Some(from_node) {
            return Err(WagonError::NotLeader(format!(
                "node `{from_node}` does not lead index `{index}`"
            )));
        }
        if ctx.schema.has_fields(&fields) {
            return Ok(());
        }
        let next = IndexSchema {
            fields,
            ..IndexSchema::clone(&ctx.schema)
        };
        wagon_schema::validate(&next)?;
        if let Err(e) = self.rebuild_under(index, &shards, next) {
            tracing::warn!(index, error = %e,
                "this copy cannot be kept under its leader's fields, and will be sent again");
            let now = self.shards(index)?;
            now.sole("following the fields of an index")?
                .set_lineage(None)?;
        }
        Ok(())
    }

    fn index_info(&self, index: &str) -> Result<IndexInfo> {
        let shards = self.shards(index)?;
        shards.require_whole_index("reporting an index's statistics")?;
        // One logical index, so one set of numbers: a caller asking how many
        // documents an index holds wants the total, not one shard's share.
        let mut stats = IndexStats {
            num_docs: 0,
            num_doc_store_records: 0,
            doc_store_hits: 0,
            doc_store_misses: 0,
            num_counter_records: 0,
            last_offset: 0,
            committed_offset: 0,
        };
        for ctx in shards.all() {
            let s = ctx.stats();
            stats.num_docs += s.num_docs;
            stats.num_doc_store_records += s.num_doc_store_records;
            stats.doc_store_hits += s.doc_store_hits;
            stats.doc_store_misses += s.doc_store_misses;
            stats.num_counter_records += s.num_counter_records;
            stats.last_offset += s.last_offset;
            stats.committed_offset += s.committed_offset;
        }
        Ok(IndexInfo {
            schema: IndexSchema::clone(&shards.schema),
            stats,
        })
    }

    fn delete_index(&self, index: &str) -> Result<()> {
        let _changing = self.schema_change.lock();
        if self.schemas.try_get(index).is_none() {
            return Err(WagonError::IndexNotFound(index.to_string()));
        }
        let shards = self.indices.write().remove(index);
        self.reopening.lock().remove(index);
        self.reopened.notify_all();
        self.held.lock().retain(|(of, _), _| of != index);
        if let Some(shards) = &shards {
            // Waits for the writes under way, and for merges, which would
            // otherwise go on creating files in a directory being removed.
            let mut open = shards.open.write();
            if let Err(e) = self.close(shards, &mut open) {
                tracing::warn!(index, error = %e, "closing an index that is being deleted");
            }
        }
        // Everything for this index lives under one directory -- index,
        // counters, docs, WAL and snapshots -- and a sharded index puts every
        // shard in a subdirectory of the same one. Renaming it deletes all of
        // that at one instant; a crash after it is finished on the next boot,
        // and one before it leaves the index whole.
        let dir = self.opts.data_dir.join("indices").join(index);
        let doomed = dir.with_file_name(format!("{index}{DELETED_SUFFIX}"));
        wagon_core::fsutil::remove_dir_all(&doomed)?;
        if dir.is_dir() {
            std::fs::rename(&dir, &doomed)?;
            wagon_core::fsutil::sync_dir(&self.opts.data_dir.join("indices"));
        }
        self.schemas.delete(index)?;
        wagon_core::fsutil::remove_dir_all(&doomed)
    }

    fn apply(&self, index: &str, op: WriteOp) -> Result<WriteAck> {
        let shards = self.shards(index)?;
        if shards.is_sharded() {
            // One operation is a batch of one, and it has to take the same
            // path: the shards share a log, so a write applied to one shard
            // alone would advance the shared offset past every other shard's
            // fence, and the next write to any of them would be refused as a
            // gap in the log. There is one write path for a sharded index.
            return self
                .apply_batch(index, vec![op])
                .pop()
                .unwrap_or_else(|| Err(WagonError::Internal("write was never routed".into())));
        }
        self.while_open(index, |shards| match shards.route_write(&op)? {
            ShardsFor::One(i) => self.apply_to(shards.at(i)?, op),
            ShardsFor::Every => self.apply_to_every(shards, &op),
        })
    }

    fn apply_batch(&self, index: &str, ops: Vec<WriteOp>) -> Vec<Result<WriteAck>> {
        let count = ops.len();
        self.while_open(index, |shards| Ok(self.apply_batch_to(index, shards, ops)))
            // The index itself is the problem, so it is every operation's
            // problem; each gets the same answer it would have got alone.
            .unwrap_or_else(|e| {
                (0..count)
                    .map(|_| {
                        Err(match &e {
                            WagonError::IndexNotFound(name) => {
                                WagonError::IndexNotFound(name.clone())
                            }
                            WagonError::Timeout(ms) => WagonError::Timeout(*ms),
                            other => WagonError::Storage(other.to_string()),
                        })
                    })
                    .collect()
            })
    }

    fn replay(&self, event: &WriteEvent) -> Result<()> {
        // An event carries the *physical* index it was written for, which for
        // a shard is `index$N`. Replay has to land on that exact shard: the
        // offsets in the event were numbered against that shard's log, and
        // re-routing by the document would send it somewhere those offsets
        // mean nothing.
        let (logical, shard) = split_shard_name(&event.index);
        self.while_open(logical, |shards| {
            let ctx = shards.at(shard).ok().cloned().ok_or_else(|| {
                WagonError::IndexNotFound(format!(
                    "{} has {} shards, but an event arrived for shard {shard}",
                    logical,
                    shards.all().len()
                ))
            })?;
            // The same routing the write took on the way in, so the event meets
            // the stream whose offsets it was numbered against.
            let stream = match ctx.stream_for(&event.op) {
                Some(i) => &ctx.streams[i],
                None => &ctx.streams[0],
            };
            let _guard = stream.shared.write_lock.lock();
            stream.writer.apply(event)?;
            Ok(())
        })
    }

    fn refresh(&self, index: &str) -> Result<()> {
        // One commit per shard, every stream's visibility point moved. A
        // caller that asked for a refresh expects to see everything it wrote,
        // and on a sharded index that means every shard: a refresh that moved
        // only some of them would make a search return a prefix of the
        // writes, which is exactly the thing refresh exists to rule out.
        self.while_open(index, |shards| {
            for ctx in shards.all() {
                let writers: Vec<_> = ctx.streams.iter().map(|s| s.writer.clone()).collect();
                Writer::commit_group_now(&writers)?;
            }
            Ok(())
        })
    }

    fn wait_for_offset(&self, index: &str, offset: LogOffset, timeout_ms: u64) -> Result<()> {
        let shards = self.shards(index)?;
        let budget = Duration::from_millis(timeout_ms);
        if shards.is_sharded() {
            // An offset names a position in one shard's log and carries
            // nothing to say which shard, so the only answerable question is
            // whether every shard has caught up with what it has accepted.
            // That is stronger than what was asked, so it cannot return early.
            let deadline = Instant::now() + budget;
            for ctx in shards.all() {
                for stream in &ctx.streams {
                    let accepted = stream.writer.next_offset();
                    if accepted == 0 {
                        continue;
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    stream.writer.wait_for_offset(accepted - 1, left)?;
                }
            }
            return Ok(());
        }
        let ctx = shards.at(0)?;
        if ctx.streams.len() == 1 {
            return ctx.streams[0].writer.wait_for_offset(offset, budget);
        }
        // With several streams the offset names a position in one of them and
        // carries nothing to say which. Waiting instead for every stream to
        // reach what it has already accepted answers a stronger question than
        // the caller asked, so it cannot answer it too early.
        let deadline = Instant::now() + budget;
        for stream in &ctx.streams {
            let accepted = stream.writer.next_offset();
            if accepted == 0 {
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            stream.writer.wait_for_offset(accepted - 1, left)?;
        }
        Ok(())
    }

    fn search(&self, req: &SearchRequest, deadline: Option<Instant>) -> Result<SearchResponse> {
        let shards = self.shards(&req.index)?;

        // One shard, either because the index has one or because the caller
        // said which. Both are ordinary single-index searches and support
        // everything a single-index search supports.
        if !shards.is_sharded() {
            let ctx = shards.at(0)?;
            let reader = ctx.index.reader();
            return self.search_on(ctx, &reader, req, deadline);
        }
        if let Some(key) = &req.routing {
            let ctx = shards.route(key)?;
            let reader = ctx.index.reader();
            return self.search_on(ctx, &reader, req, deadline);
        }
        self.search_scattered(&shards, req, deadline)
    }

    fn scroll_start(
        &self,
        req: &SearchRequest,
        ttl_ms: u64,
        deadline: Option<Instant>,
    ) -> Result<(SearchResponse, String)> {
        // A scroll is a position in one reader, so it needs one shard. With a
        // routing key that is no restriction: the shard that can answer the
        // query is the shard the walk belongs on. Without one there is nothing
        // sensible to return -- a cursor from a merged result describes a
        // position in no single index -- so this refuses rather than inventing
        // one.
        let shards = self.shards(&req.index)?;
        let ctx = match req.routing.as_deref() {
            Some(key) if shards.is_sharded() => shards.route(key)?.clone(),
            _ => shards.sole("scroll")?.clone(),
        };
        // This reader is the scroll's point in time. It is held until the
        // scroll is cleared or expires, so every page walks the same index.
        let reader = ctx.index.reader();
        let mut first = req.clone();
        // An empty cursor means "start at the beginning and tell me where the
        // page ended"; without it no position comes back to carry forward.
        first.cursor = Some(String::new());
        let resp = self.search_on(&ctx, &reader, &first, deadline)?;
        let id = self.scrolls.open(
            reader,
            ctx.clone(),
            first,
            resp.cursor.clone(),
            resp.total,
            std::time::Duration::from_millis(ttl_ms),
        )?;
        Ok((resp, id))
    }

    /// Also returns the index the scroll is walking, because a caller holding
    /// only a scroll id has no other way to label the hits it gets back.
    fn scroll_next(
        &self,
        id: &str,
        ttl_ms: u64,
        deadline: Option<Instant>,
    ) -> Result<(SearchResponse, String)> {
        let mut held = self.scrolls.check_out(id)?;
        held.expires = Instant::now() + std::time::Duration::from_millis(ttl_ms);

        // A walk that reached the end keeps answering, with no hits. The caller
        // stops when a page is empty, which is how OpenSearch's scroll ends.
        let Some(cursor) = held.cursor.clone() else {
            let spent = SearchResponse {
                took_ms: 0,
                total: held.total,
                timed_out: false,
                hits: Vec::new(),
                aggs: Default::default(),
                cursor: None,
            };
            let index = held.req.index.clone();
            self.scrolls.check_in(id, held);
            return Ok((spent, index));
        };

        // The shard this scroll was opened on. The page itself comes from
        // `held.reader`, which is already pinned to that shard, so this is not
        // what keeps the walk on the right data -- it is the counters and the
        // schema the query is compiled against, which belong to the shard the
        // reader came from. Looking the index up by name again would take them
        // from shard zero.
        let ctx = held.ctx.clone();
        let mut req = held.req.clone();
        req.cursor = Some(cursor);
        match self.search_on(&ctx, &held.reader, &req, deadline) {
            Ok(mut page) => {
                held.cursor = page.cursor.take();
                // One total for the whole walk, taken at the first page: the
                // reader has not moved, so a later page cannot honestly report
                // a different one.
                page.total = held.total;
                let index = held.req.index.clone();
                self.scrolls.check_in(id, held);
                Ok((page, index))
            }
            // A failed page does not end the scroll: put it back so the caller
            // can retry rather than lose the walk and start again.
            Err(e) => {
                self.scrolls.check_in(id, held);
                Err(e)
            }
        }
    }

    fn scroll_clear(&self, id: &str) -> Result<bool> {
        Ok(self.scrolls.clear(id))
    }

    fn scroll_clear_all(&self) -> Result<usize> {
        Ok(self.scrolls.clear_all())
    }

    fn node_id(&self) -> String {
        self.opts.node_id.clone()
    }

    fn local_term_stats(
        &self,
        index: &str,
        req: &SearchRequest,
        only: Option<&[usize]>,
    ) -> Result<ClusterStats> {
        let shards = self.shards(index)?;
        TantivyEngine::local_term_stats(self, &shards, req, only)
    }

    fn search_local(
        &self,
        req: &SearchRequest,
        stats: Option<&ClusterStats>,
        only: Option<&[usize]>,
        deadline: Option<Instant>,
    ) -> Result<LocalSearch> {
        let shards = self.shards(&req.index)?;
        self.search_local_partial(&shards, req, stats, only, deadline)
    }

    fn suggest_local(
        &self,
        index: &str,
        specs: &BTreeMap<String, TermSuggest>,
        only: Option<&[usize]>,
    ) -> Result<BTreeMap<String, Vec<Candidates>>> {
        let shards = self.shards(index)?;
        let here = shards.chosen(only)?;
        let Some(first) = here.first() else {
            return Ok(BTreeMap::new());
        };
        let qctx = wagon_query::QueryCtx::from_reader(&first.index.reader());
        let searchers: Vec<tantivy::Searcher> = here
            .iter()
            .map(|ctx| ctx.index.reader().searcher().clone())
            .collect();
        specs
            .iter()
            .map(|(name, spec)| {
                let found = wagon_query::suggest::candidates(&qctx, &searchers, spec)?;
                Ok((name.clone(), found))
            })
            .collect()
    }

    fn merge_aggs(
        &self,
        req: &SearchRequest,
        parts: Vec<wagon_collect::AggFruits>,
    ) -> Result<BTreeMap<String, serde_json::Value>> {
        let shards = self.shards(&req.index)?;
        wagon_collect::AggsPlan::for_merge(&req.aggs, &shards.schema)?.merge(parts)
    }

    fn shard_readers(&self, index: &str) -> Result<Vec<Vec<Option<String>>>> {
        let shards = self.shards(index)?;
        let mut out = Vec::with_capacity(shards.parts.len());
        for shard in 0..shards.parts.len() {
            let copies = shards.copies(shard);
            let mut candidates: Vec<Option<String>> = Vec::new();

            // The primary first, even when a replica of the shard is on this
            // very node and answering locally would save the round trip.
            //
            // Replication here is asynchronous in the only sense that
            // matters: the primary acknowledges a write once it holds it
            // durably, and a replica has it a moment later. Reading the
            // replica by preference would make "write then read" return the
            // state before the write for no reason the caller could see.
            // Elasticsearch round-robins across every copy and has exactly
            // that behaviour as its normal case; here it is the failover
            // case, which is the difference between a surprise and a
            // trade-off.
            // An index that names no nodes has no copies listed and is
            // wholly this node's.
            if copies.is_empty() {
                if shards.at(shard).is_ok() {
                    candidates.push(None);
                }
                out.push(candidates);
                continue;
            }
            // The primary, then the replicas in the order the placement
            // gives, so every node fails over the same way and a shard is
            // not asked of two different replicas by two coordinators.
            for node in copies {
                if *node == self.opts.node_id {
                    candidates.push(None);
                } else if let Some(url) = self.opts.peers.get(node) {
                    candidates.push(Some(url.clone()));
                } else {
                    // Checked when the index opened, so this is a placement
                    // that changed underneath a running node rather than a
                    // misconfiguration. The shard simply has one fewer place
                    // to be read from.
                    tracing::warn!(
                        index,
                        shard,
                        node,
                        "a copy of this shard is on a node with no address"
                    );
                }
            }
            out.push(candidates);
        }
        Ok(out)
    }

    fn placement_peers(&self, index: &str) -> Result<Vec<(String, bool)>> {
        let schema = self.schemas.get(index)?;
        if schema.shard_nodes.is_none() {
            return Ok(Vec::new());
        }
        let named = schema.nodes();
        let peers = self.opts.peers.iter();
        Ok(peers
            .map(|(node, url)| (url.clone(), named.contains(&node.as_str())))
            .collect())
    }

    fn copies_at(
        &self,
        index: &str,
        from_node: &str,
        stream: &str,
    ) -> Result<BTreeMap<usize, CopyAt>> {
        let shards = self.shards(index)?;
        let want = format!("{PEER_SOURCE_PREFIX}{from_node}:{stream}");
        let mut out = BTreeMap::new();
        for (i, ctx) in shards.parts.iter().enumerate() {
            let Some(ctx) = ctx else { continue };
            let Some(s) = ctx.streams.iter().find(|s| s.writer.source_name() == want) else {
                continue;
            };
            let applied = ctx.streams.iter().any(|s| s.writer.next_offset() > 0);
            out.insert(
                i,
                CopyAt {
                    next: s.writer.next_offset(),
                    lineage: ctx.lineage.lock().clone(),
                    empty: !applied && ctx.docs.is_empty() && ctx.index.num_docs() == 0,
                },
            );
        }
        Ok(out)
    }

    fn feeds(&self, index: &str, node_url: &str, stream: &str) -> Result<Feed> {
        let shards = self.shards(index)?;
        let mut feed = Feed {
            shards: BTreeMap::new(),
            start: 0,
            end: 0,
        };
        for (i, ctx) in shards.parts.iter().enumerate() {
            let Some(ctx) = ctx.as_ref().filter(|c| !c.follows_anyone()) else {
                continue;
            };
            let copied_there = shards
                .copies(i)
                .iter()
                .skip(1)
                .any(|node| self.opts.peers.get(node).is_some_and(|url| url == node_url));
            if !copied_there {
                continue;
            }
            feed.shards.insert(i, ctx.lineage.lock().clone());
            let mut logs = ctx.streams.iter().map(|s| &s.shared);
            if let Some(WriteLog::Local(wal)) =
                logs.find(|s| s.source_name == stream).map(|s| &s.log)
            {
                feed.start = wal.segments().first().copied().unwrap_or(0);
                feed.end = wal.next_offset();
            }
        }
        Ok(feed)
    }

    fn start_copy(&self, index: &str, shard: usize, lineage: &Lineage) -> Result<()> {
        self.while_open(index, |shards| {
            let ctx = shards.at(shard)?;
            // Held until it is written. The first writes to a new index are
            // pushed side by side, and each finds a copy that has no name yet.
            let mut named = ctx.lineage.lock();
            if named.is_none() {
                ctx.write_lineage(Some(lineage))?;
                *named = Some(lineage.clone());
            }
            Ok(())
        })
    }

    fn stage_copy(&self, index: &str, shard: usize, token: &str) -> Result<StagedCopy> {
        use wagon_core::store::Snapshotter as _;
        let dir = self.opts.data_dir.join(crate::relocate::WORK_DIR);
        let dir = dir.join("out").join(token);
        self.while_open(index, |shards| {
            let ctx = shards.at(shard)?;
            if ctx.follows_anyone() {
                return Err(WagonError::NotLeader(format!(
                    "this node no longer leads shard `{}`",
                    ctx.name
                )));
            }
            // Before the snapshot, so that nothing after it can go.
            for s in &ctx.streams {
                let from = s.writer.next_offset();
                s.shared.held.lock().staged.insert(token.into(), from);
            }
            let lineage = ctx.lineage.lock().clone();
            let id = ctx.snapshotter.snapshot(&Checkpoint::default())?;
            let from = ctx.snapshotter.snapshot_path(&id).ok_or_else(|| {
                WagonError::Storage(format!("snapshot {id} of `{}` has no path", ctx.name))
            })?;
            wagon_core::fsutil::remove_dir_all(&dir)?;
            wagon_core::fsutil::create_dir_all(dir.parent().unwrap_or(&dir))?;
            // Linked, because the snapshotter may prune it while it is sent.
            wagon_ingest::fsutil::link_or_copy_dir_all(&from, &dir)?;
            // The copy may have missed fields that were added since.
            let schema = serde_json::to_vec_pretty(ctx.schema.as_ref())?;
            wagon_core::fsutil::atomic_write(&dir.join(SCHEMA_FILE), &schema)?;
            Ok((ctx.name.clone(), lineage, id))
        })
        .and_then(|(physical, lineage, id)| {
            let manifest = crate::relocate::manifest_of(&dir, index, shard, &physical, &id)?;
            Ok(StagedCopy {
                dir: dir.clone(),
                manifest,
                lineage,
            })
        })
    }

    fn end_copy(&self, index: &str, token: &str) {
        let dir = self.opts.data_dir.join(crate::relocate::WORK_DIR);
        let _ = std::fs::remove_dir_all(dir.join("out").join(token));
        if let Ok(shards) = self.shards(index) {
            for ctx in shards.led() {
                for s in &ctx.streams {
                    s.shared.held.lock().staged.remove(token);
                }
            }
        }
    }

    fn install_copy(
        &self,
        index: &str,
        shard: usize,
        from_node: &str,
        lineage: Option<&Lineage>,
        staged: &std::path::Path,
    ) -> Result<()> {
        let _changing = self.schema_change.lock();
        // The leader's offsets are under the leader's own names for its logs.
        // Here they are the offsets of a log that belongs to that node.
        let path = staged.join(wagon_snapshot::CHECKPOINT_FILE);
        let mut checkpoint: Checkpoint = serde_json::from_slice(&std::fs::read(&path)?)?;
        checkpoint.offsets = std::mem::take(&mut checkpoint.offsets)
            .into_iter()
            .filter(|(name, _)| !crate::relocate::is_foreign_source(name))
            .map(|(name, at)| (format!("{PEER_SOURCE_PREFIX}{from_node}:{name}"), at))
            .collect();
        wagon_core::fsutil::atomic_write(&path, &serde_json::to_vec_pretty(&checkpoint)?)?;

        let shards = self.shards(index)?;
        let mut schema = IndexSchema::clone(&shards.schema);
        let sent = staged.join(SCHEMA_FILE);
        if let Some(theirs) = wagon_core::fsutil::read_json::<IndexSchema>(&sent)? {
            if shards.parts.len() == 1 {
                schema.fields = theirs.fields;
            } else if schema.fields != theirs.fields {
                return Err(WagonError::BadRequest(format!(
                    "node `{from_node}` has other fields for index `{index}` than this node"
                )));
            }
        }
        let mut open = shards.open.write();
        if !*open || shards.primary_of(shard) != Some(from_node) {
            return Err(WagonError::NotLeader(format!(
                "node `{from_node}` no longer leads shard {shard} of index `{index}`"
            )));
        }
        let ctx = shards.at(shard)?;
        for other in shards.all() {
            if !Arc::ptr_eq(&other, ctx) {
                other.keep_across_a_reopen()?;
            }
        }
        // Or its next snapshot, of what is being replaced, would be newer.
        drop(ctx.scheduler.lock().take());
        // The name after the contents. The other way round, a crash between
        // the two would leave the old contents under the new name, and
        // nothing would replace them.
        let adopted = ctx.snapshotter.adopt(staged);
        let adopted = adopted.and_then(|_| {
            // Where a crash comes before this, `adopt_rebuilt` does it.
            self.schemas.put(schema.clone())?;
            ctx.set_lineage(lineage)
        });
        let now = IndexSchema::clone(&*self.schemas.get(index)?);
        let reopened = self.reopen_closing(index, now, &shards, &mut open);
        adopted.and(reopened)
    }

    fn replication_peers(&self, index: &str) -> Result<Vec<String>> {
        if self.opts.object_replication.is_some() {
            return Ok(Vec::new());
        }
        Ok(self.fed(self.shards(index)?.as_ref()))
    }

    fn copy_wants(&self, index: &str, node_url: &str, stream: &str, next: Option<LogOffset>) {
        let key = (index.to_string(), stream.to_string());
        // Only of a log that is open, or was a moment ago.
        if let Some(held) = self.held.lock().get(&key) {
            held.lock().copies.insert(node_url.to_string(), next);
        }
    }

    fn log_streams(&self, index: &str) -> Result<Vec<String>> {
        let shards = self.shards(index)?;
        let Some(ctx) = shards.all().into_iter().next() else {
            return Ok(Vec::new());
        };
        Ok(ctx
            .streams
            .iter()
            .map(|s| s.shared.source_name.clone())
            .collect())
    }

    fn log_batch(
        &self,
        index: &str,
        stream: &str,
        from: wagon_core::LogOffset,
        max: usize,
    ) -> Result<Vec<wagon_core::WriteEvent>> {
        let shards = self.shards(index)?;
        for ctx in shards.all() {
            for s in &ctx.streams {
                if s.shared.source_name == stream {
                    return s.shared.log.read_from(stream, from, max);
                }
            }
        }
        Err(WagonError::BadRequest(format!(
            "index `{index}` has no write stream named `{stream}` on this node"
        )))
    }

    fn apply_replicated(
        &self,
        index: &str,
        from_node: &str,
        stream: &str,
        events: &[wagon_core::WriteEvent],
        only: Option<&[usize]>,
        under: &crate::engine::SenderFields<'_>,
        refresh: bool,
    ) -> Result<Option<wagon_core::LogOffset>> {
        self.while_open(index, |shards| {
            // Asked here, where the fields cannot change until the events are
            // in. Asked any earlier, they could be gone again by now.
            if !under.fit(&shards.schema) {
                return Ok(None);
            }
            let want = format!("{PEER_SOURCE_PREFIX}{from_node}:{stream}");

            // Every shard here that follows that node, and only those. A shard
            // this node is primary for must never see another node's events: its
            // own log is the record of what it holds, and an event from
            // elsewhere would make the two disagree.
            let mut next: Option<wagon_core::LogOffset> = None;
            let mut found = false;
            for shard in 0..shards.parts.len() {
                if shards.primary_of(shard) != Some(from_node)
                    || only.is_some_and(|only| !only.contains(&shard))
                {
                    continue;
                }
                let Ok(ctx) = shards.at(shard) else { continue };
                for s in &ctx.streams {
                    if s.writer.source_name() != want {
                        continue;
                    }
                    found = true;
                    s.writer.apply_batch(events)?;
                    if refresh {
                        // Applied is not searchable. A replica that held the
                        // document but had not committed it would answer a
                        // failover read exactly as though the write had never
                        // reached it.
                        s.writer.commit_now()?;
                    }
                    let here = s.writer.next_offset();
                    next = Some(match next {
                        // The slowest shard decides what to send next: a shard
                        // that is further along will drop the repeat on its own
                        // fence, while one that is behind would never be sent
                        // what it is missing.
                        Some(lowest) => lowest.min(here),
                        None => here,
                    });
                }
            }
            if !found {
                return Err(WagonError::BadRequest(format!(
                    "this node holds no replica of index `{index}` following node \
                 `{from_node}` on stream `{stream}`. Its placement and the sending \
                 node's disagree; one of them has a stale schema."
                )));
            }
            Ok(Some(next.unwrap_or(0)))
        })
    }

    fn schema_of(&self, index: &str) -> Result<IndexSchema> {
        self.schemas.get(index).map(|s| IndexSchema::clone(&s))
    }

    fn adopt_placement(&self, index: &str, incoming: IndexSchema) -> Result<()> {
        let current = self.schemas.get(index)?;

        // Everything but the placement has to be what is already here. The
        // comparison is made by putting the incoming placement onto a copy
        // of the current schema and requiring the result to be identical:
        // that way a field added to `IndexSchema` later is covered by this
        // check without anyone remembering to add it, which is the sort of
        // thing nobody remembers.
        let mut as_if = IndexSchema::clone(&current);
        as_if.shard_nodes = incoming.shard_nodes.clone();
        as_if.placement_version = incoming.placement_version;
        if as_if != incoming {
            return Err(WagonError::BadRequest(format!(
                "this is a placement change for index `{index}`, and the schema \
                 sent differs from the one here in more than its placement. Only \
                 `shard_nodes` may be changed this way; everything else is an \
                 index change, which goes through the index routes."
            )));
        }
        if current.shard_nodes == incoming.shard_nodes {
            let _changing = self.schema_change.lock();
            let mut now = IndexSchema::clone(&*self.schemas.get(index)?);
            if now.shard_nodes == incoming.shard_nodes
                && incoming.placement_version > now.placement_version
            {
                now.placement_version = incoming.placement_version;
                self.schemas.put(now)?;
            }
            return Ok(());
        }

        if let Err(e) = self.change_placement(index, incoming) {
            // Opened again as it was, so the index is served rather than
            // left closed by a placement change that did not take.
            self.undo_placement(index, &current);
            if matches!(e, WagonError::NotLeader(_)) {
                return Err(e);
            }
            return Err(WagonError::Internal(format!(
                "the placement for index `{index}` was accepted and then the \
                 shards it asks for could not be opened ({e}). The placement \
                 has been put back as it was."
            )));
        }
        Ok(())
    }

    fn take_over_shards(
        &self,
        index: &str,
        shard: Option<usize>,
    ) -> Result<crate::engine::Promotion> {
        use crate::engine::{Promoted, Promotion, Skipped};

        let schema = self.schemas.get(index)?;
        let me = self.opts.node_id.clone();
        let Some(nodes) = schema.shard_nodes.as_ref() else {
            return Err(WagonError::BadRequest(format!(
                "index `{index}` does not place its shards across nodes, so there \
                 is no leadership to take over."
            )));
        };

        let count = schema.shards.max(1);
        let targets: Vec<usize> = match shard {
            Some(s) if s >= count => {
                return Err(WagonError::BadRequest(format!(
                    "index `{index}` has {count} shard(s), so there is no shard {s}."
                )))
            }
            Some(s) => vec![s],
            // Every shard this node could take over. Asking for the whole
            // index is the normal case: a node dies holding several shards,
            // and whoever is taking over wants them all in one call rather
            // than a call per shard, each of which could half-succeed.
            None => (0..count).collect(),
        };

        let mut out = Promotion::default();
        // The placement as it will be, built whole before anything is
        // written. A promotion that changed two shards and failed on the
        // third would leave a placement nobody asked for.
        let mut placement: Vec<Vec<String>> =
            (0..count).map(|i| nodes.copies(i).to_vec()).collect();

        for s in targets {
            let copies = &placement[s];
            if copies.first().map(String::as_str) == Some(me.as_str()) {
                out.skipped.push(Skipped {
                    index: index.to_string(),
                    shard: s,
                    reason: format!("node `{me}` already leads this shard"),
                });
                continue;
            }
            let Some(at) = copies.iter().position(|n| *n == me) else {
                out.skipped.push(Skipped {
                    index: index.to_string(),
                    shard: s,
                    reason: format!(
                        "node `{me}` holds no copy of this shard, so it has nothing \
                         to lead with. Its copies are on {}.",
                        copies.join(", ")
                    ),
                });
                continue;
            };
            let from = placement[s][0].clone();
            // Rotated, not swapped. The order of the copies after the leader
            // is the order the next promotion will walk, so an unrelated
            // node must not be moved up the queue by a promotion it was not
            // part of.
            let mine = placement[s].remove(at);
            placement[s].insert(0, mine);
            out.promoted.push(Promoted {
                index: index.to_string(),
                shard: s,
                from,
                epoch: wagon_core::Epoch::none(),
            });
        }

        if out.promoted.is_empty() {
            return Ok(out);
        }

        // Written before the reopen, because the schema is what a restart
        // reads. A node that reopened as leader and then failed to record it
        // would lead until it next restarted and then quietly stop, which is
        // the worst of both.
        let mut next = IndexSchema::clone(&schema);
        next.shard_nodes = Some(wagon_core::schema::ShardNodes::Replicated(placement));
        next.placement_version += 1;
        if let Err(e) = self.change_placement(index, next) {
            // Put the placement back, and open the index again under it.
            // The shards on disk are untouched, so the node can be exactly
            // what it was, and leaving it serving beats leaving it closed
            // by a promotion that did not take.
            self.undo_placement(index, &schema);
            return Err(WagonError::Internal(format!(
                "node `{me}` recorded itself as leader of index `{index}` and \
                 then could not open the shards to lead them ({e}). The \
                 placement has been put back as it was."
            )));
        }

        let epoch = self.leadership.read().epoch.clone();
        for p in &mut out.promoted {
            p.epoch = epoch.clone();
        }
        Ok(out)
    }

    fn census(&self) -> Result<Vec<crate::engine::IndexCensus>> {
        let mut out = Vec::new();
        for index in self.list_indices()? {
            let Some(schema) = self.schemas.try_get(&index) else {
                continue;
            };
            let n = schema.shards.max(1);
            let shards = (0..n)
                .map(|i| match schema.shard_nodes.as_ref() {
                    // No placement means this node alone, which is the
                    // single-machine engine: one copy, here, always up.
                    None => vec![self.opts.node_id.clone()],
                    Some(nodes) => nodes.copies(i).to_vec(),
                })
                .collect();
            out.push(crate::engine::IndexCensus { index, shards });
        }
        Ok(out)
    }

    fn peer_nodes(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .opts
            .peers
            .iter()
            .map(|(node, url)| (node.clone(), url.clone()))
            .collect();
        out.sort();
        out
    }

    fn restore_from(
        &self,
        repo: &wagon_snapshot::repository::Repository,
        name: &str,
        index: &str,
        scratch: &std::path::Path,
    ) -> Result<Vec<usize>> {
        if self.schemas.try_get(index).is_some() {
            return Err(WagonError::AlreadyExists(format!(
                "index `{index}` exists on this node. Restoring over an index that \
                 is being read from would swap its files underneath the searches \
                 running against them. Delete it first, or restore onto a cluster \
                 that does not have it."
            )));
        }

        // Which physical shards of this index the repository holds, and what
        // the index was when it was backed up. Both come out of the backup:
        // a restore that needed the cluster to already know the index would
        // not be a restore.
        let mut shards_in_backup: Vec<(usize, String)> = Vec::new();
        for physical in repo.indices(scratch)? {
            let (logical, shard) = split_shard_name(&physical);
            if logical == index {
                shards_in_backup.push((shard, physical));
            }
        }
        if shards_in_backup.is_empty() {
            return Err(WagonError::IndexNotFound(format!(
                "no backup of index `{index}` in this repository"
            )));
        }
        shards_in_backup.sort();

        let fetched_root = scratch.join(format!("restore-{index}-{name}"));
        let _ = std::fs::remove_dir_all(&fetched_root);
        std::fs::create_dir_all(&fetched_root)?;

        // Every shard's copy is fetched before anything is written where the
        // engine would find it. A restore that opened the shards it had
        // managed to fetch and then failed would leave an index that looked
        // whole and was missing documents, which is worse than one that is
        // not there.
        let mut staged: Vec<(usize, std::path::PathBuf)> = Vec::new();
        let mut schema: Option<IndexSchema> = None;
        for (shard, physical) in &shards_in_backup {
            let store = repo.store_for(physical, scratch)?;
            if !store.list()?.iter().any(|existing| existing == name) {
                return Err(WagonError::IndexNotFound(format!(
                    "the repository has no backup `{name}` of shard {shard} of index \
                     `{index}`, though it has other shards of it. Restoring part of \
                     an index would silently lose the rest."
                )));
            }
            let here = fetched_root.join(physical);
            match store.local_path(name) {
                Some(path) => wagon_ingest::fsutil::copy_dir_all(&path, &here)?,
                None => store.fetch(name, &here)?,
            }
            if schema.is_none() {
                let raw = std::fs::read(here.join(SCHEMA_FILE)).map_err(|e| {
                    WagonError::Storage(format!(
                        "backup `{name}` of index `{index}` carries no schema ({e}). It \
                         was taken by a version that did not store one; create the \
                         index first and restore onto a cluster that has it."
                    ))
                })?;
                schema = Some(
                    serde_json::from_slice(&raw)
                        .map_err(|e| WagonError::Storage(format!("unreadable schema: {e}")))?,
                );
            }
            staged.push((*shard, here));
        }

        let schema = schema.expect("at least one shard, so at least one schema");
        if schema.name != index {
            return Err(WagonError::Storage(format!(
                "backup `{name}` is filed under index `{index}` but its schema names \
                 `{}`. The repository has been edited by hand.",
                schema.name
            )));
        }
        let n = schema.shards.max(1);
        if staged.len() != n {
            return Err(WagonError::IndexNotFound(format!(
                "index `{index}` had {n} shard(s) when it was backed up and the \
                 repository holds {}. Restoring would lose the rest.",
                staged.len()
            )));
        }

        // Which of them are this node's. A node named by none of the shards
        // restores nothing and says so, rather than failing: on a
        // distributed index most nodes are in exactly that position for most
        // indices, and a restore that spans the cluster asks every one.
        let mine: Vec<usize> = (0..n)
            .filter(|i| match schema.shard_nodes.as_ref() {
                None => true,
                Some(nodes) => nodes.copies(*i).contains(&self.opts.node_id),
            })
            .collect();
        if mine.is_empty() {
            let _ = std::fs::remove_dir_all(&fetched_root);
            return Ok(Vec::new());
        }

        // Put each one where a boot would look for it. Restoring through the
        // snapshot directory rather than over the live files means the code
        // that reads it is the code that runs on every boot, already proven
        // by every restart -- and an interrupted restore leaves an index
        // that was never created rather than one half-overwritten.
        let base = self.opts.data_dir.join("indices").join(index);
        // No schema names this index, so whatever is here was left by a
        // restore that did not finish.
        wagon_core::fsutil::remove_dir_all(&base)?;
        for (shard, from) in &staged {
            if !mine.contains(shard) {
                continue;
            }
            let dir = if n == 1 {
                base.clone()
            } else {
                base.join(format!("shard-{shard}"))
            };
            let store = LocalDirStore::new(dir.join("snapshots"))?;
            let into = store.staging_dir(name)?;
            wagon_ingest::fsutil::copy_dir_all(from, &into)?;

            // The offsets in the backup's checkpoint count a log that no
            // longer exists. The restored index starts with an empty one, so
            // its first write gets offset 0 -- which the writer would drop as
            // already applied if it resumed at the offset the backup
            // recorded. The write is accepted, acknowledged, and silently
            // never indexed.
            //
            // Clearing them is right rather than merely convenient: a
            // snapshot's files already hold everything below its offsets, so
            // a fence of zero against a fresh log replays nothing and loses
            // nothing. What the offsets were for was resuming against the
            // same log, and there isn't one.
            let cp_path = into.join(wagon_snapshot::CHECKPOINT_FILE);
            if cp_path.exists() {
                let raw = std::fs::read(&cp_path)?;
                let mut cp: wagon_core::event::Checkpoint = serde_json::from_slice(&raw)
                    .map_err(|e| WagonError::Storage(format!("unreadable checkpoint: {e}")))?;
                cp.offsets.clear();
                std::fs::write(
                    &cp_path,
                    serde_json::to_vec_pretty(&cp)
                        .map_err(|e| WagonError::Storage(e.to_string()))?,
                )?;
            }
            store.publish(name, &into)?;
        }
        let _ = std::fs::remove_dir_all(&fetched_root);

        // Only now does the index exist. `create_index` writes the schema and
        // opens the shards, and opening one restores the newest snapshot in
        // its directory -- which is the one just put there.
        match self.create_index(schema)? {
            Created::Yes | Created::AlreadyIdentical => {}
        }
        Ok(mine)
    }

    fn is_distributed(&self, index: &str) -> bool {
        self.shards(index)
            .map(|s| !s.primary_for_whole_index(&self.opts.node_id))
            .unwrap_or(false)
    }

    fn must_scatter(&self, index: &str, routing: Option<&str>) -> bool {
        let Ok(shards) = self.shards(index) else {
            return false;
        };
        if shards.primary_for_whole_index(&self.opts.node_id) {
            return false;
        }
        match routing {
            // One shard, and `route_to_peer` would have forwarded the
            // request already if that shard were not here.
            Some(key) => shards.at(shards.schema.shard_of(key)).is_err(),
            None => true,
        }
    }

    fn route_op_to_peer(&self, index: &str, op: &WriteOp) -> Result<Option<String>> {
        let shards = self.shards(index)?;
        if shards.primary_for_whole_index(&self.opts.node_id) {
            return Ok(None);
        }
        match shards.route_write(op)? {
            ShardsFor::One(shard) => {
                // Holding a copy is not the same as being allowed to write
                // to it. A replica that applied the write itself would have
                // a document the primary never saw, and the next thing the
                // primary replicated would overwrite it -- a write
                // acknowledged and then silently lost. One node applies, and
                // the schema says which.
                if shards.primary_of(shard) == Some(self.opts.node_id.as_str()) {
                    return Ok(None);
                }
                // An index that names no nodes is wholly this node's.
                if shards.copies(shard).is_empty() && shards.at(shard).is_ok() {
                    return Ok(None);
                }
                self.peer_url(index, &shards, shard).map(Some)
            }
            // It has to reach every shard, and they are not all here. There
            // is no one node to send it to: forwarding it anywhere would
            // apply it to that node's shards and silently miss the rest.
            ShardsFor::Every => Err(WagonError::BadRequest(format!(
                "this operation on index `{index}` cannot be placed on one shard, and \
                 the index's shards are on more than one node. Give it a routing key, \
                 or send it to each node. Writes that span nodes are not built yet."
            ))),
        }
    }

    fn route_to_peer(&self, index: &str, routing: Option<&str>) -> Result<Option<String>> {
        let shards = self.shards(index)?;
        if shards.primary_for_whole_index(&self.opts.node_id) {
            return Ok(None);
        }
        // Only a request that names one shard has one node. Without a routing
        // key the answer needs every shard, and the engine's own refusal says
        // that better than a forward to a node that would refuse identically.
        let Some(key) = routing else {
            return Ok(None);
        };
        let shard = shards.schema.shard_of(key);
        if shards.at(shard).is_ok() {
            return Ok(None);
        }
        let node = shards.owner(shard).node;
        self.opts
            .peers
            .get(&node)
            .cloned()
            .map(Some)
            .ok_or_else(|| {
                WagonError::Internal(format!(
                    "index `{index}` places shard {shard} on node `{node}`, which has no \
                 address. This should have been caught when the index opened."
                ))
            })
    }

    fn readers_of(&self, index: &str, routing: &str) -> Result<Vec<Option<String>>> {
        let shards = self.shards(index)?;
        if shards.primary_for_whole_index(&self.opts.node_id) {
            return Ok(vec![None]);
        }
        let shard = shards.schema.shard_of(routing);
        let readers = self.shard_readers(index)?.into_iter().nth(shard);
        let readers = readers.unwrap_or_default();
        if readers.is_empty() {
            // Nobody to ask, and the engine says why better than this could.
            return Ok(vec![None]);
        }
        Ok(readers)
    }

    fn count(&self, index: &str, query: &Query) -> Result<usize> {
        let shards = self.shards(index)?;
        shards.require_whole_index("counting an index")?;
        if shards.is_sharded() && query.matches_by_score() {
            // The one count that is not a sum of independent ones: whether a
            // document matches depends on every shard's statistics.
            let req = SearchRequest {
                size: 0,
                track_total_hits: true,
                ..SearchRequest::new(index, query.clone())
            };
            return Ok(self.search_scattered(&shards, &req, None)?.total);
        }
        // Counting needs no scores, so shards are independent and the total is
        // the sum: no statistics have to be shared and nothing has to be
        // merged beyond addition.
        let mut total = 0usize;
        for ctx in shards.all() {
            let reader = ctx.index.reader();
            let counters = ctx.counters.snapshot();
            let params = BTreeMap::new();
            let qctx = self.query_ctx(&reader, counters, &params, now_ms());
            let compiled = wagon_query::compile(query, &qctx)?;
            total += reader
                .searcher()
                .search(compiled.as_ref(), &Count)
                .map_err(|e| WagonError::Internal(format!("count failed: {e}")))?;
        }
        Ok(total)
    }

    fn analyze(&self, index: &str, req: &AnalyzeRequest) -> Result<AnalyzeResponse> {
        // Reads the schema and no documents, so any shard answers; every
        // shard carries the same schema.
        let shards = self.shards(index)?;
        let ctx = shards.any()?;
        let analyzer = match (&req.field, &req.analyzer) {
            (Some(field), _) => analyzer_for(&ctx.schema, field)?,
            (None, Some(a)) => a.clone(),
            (None, None) => wagon_analysis::STANDARD.to_string(),
        };
        // Asked of this index and not of the process-wide set, which does not
        // hold the analyzers an index defines for itself. This refused those
        // as unknown, and they are the ones worth asking about.
        let mut pipeline = ctx.index.tokenizers().get(&analyzer).ok_or_else(|| {
            let mut known = wagon_analysis::default_registry().names();
            known.extend(ctx.schema.analyzers.iter().map(|a| a.name.clone()));
            WagonError::BadRequest(format!(
                "unknown analyzer {analyzer:?}; registered: {}",
                known.join(", ")
            ))
        })?;
        let mut tokens = Vec::new();
        let mut stream = pipeline.token_stream(&req.text);
        while stream.advance() {
            let t = stream.token();
            tokens.push(AnalyzeToken {
                token: t.text.clone(),
                start_offset: t.offset_from,
                end_offset: t.offset_to,
                position: t.position,
            });
        }
        Ok(AnalyzeResponse { analyzer, tokens })
    }

    fn explain(&self, index: &str, req: &ExplainRequest) -> Result<ExplainResponse> {
        // Explaining needs the shard the document is actually on, and the id
        // alone does not say which that is when documents are routed by some
        // other field. So this asks each candidate shard for the document and
        // explains against the one that has it -- the same search the id
        // lookups do, for the same reason.
        let shards = self.shards(index)?;
        let (ctx, reader, address) = {
            let mut found = None;
            for i in shards.shard_indices_for_id(&req.id) {
                let ctx = shards.at(i)?.clone();
                let reader = ctx.index.reader();
                if let Some(address) = reader.doc_address(&req.id)? {
                    found = Some((ctx, reader, address));
                    break;
                }
            }
            found.ok_or_else(|| WagonError::DocNotFound(req.id.clone()))?
        };
        let counters = ctx.counters.snapshot();
        let qctx = self.query_ctx(&reader, counters, &req.params, now_ms());
        let compiled = wagon_query::compile(&req.query, &qctx)?;

        let (matched, score, details) =
            match wagon_query::explain(compiled.as_ref(), reader.searcher(), address) {
                Ok(explanation) => (
                    true,
                    explanation.value(),
                    serde_json::to_value(&explanation).unwrap_or(serde_json::Value::Null),
                ),
                Err(e) => (false, 0.0, serde_json::json!({ "reason": e.to_string() })),
            };
        Ok(ExplainResponse {
            id: req.id.clone(),
            matched,
            score,
            explanation: serde_json::json!({
                "kind": query_kind(&req.query),
                "matched": matched,
                "score": score,
                "details": details,
            }),
        })
    }

    fn counters_get(&self, index: &str, id: &DocId) -> Result<crate::engine::DocCounters> {
        let shards = self.shards(index)?;
        let candidates = shards.lookup_by_id(id)?;
        // The first shard that actually holds a record answers. A routed
        // index can have several candidates and only one of them has the
        // document; an id-sharded one has exactly one candidate.
        for ctx in &candidates {
            if ctx.counters.has(id) {
                return Ok(crate::engine::DocCounters {
                    found: true,
                    counters: ctx.counters.all_for(id),
                });
            }
        }
        // Nothing has ever counted this id. The declared counters at their
        // defaults are still the right answer -- they are what a query
        // scoring the document would read -- and every shard carries the
        // same schema, so any candidate can produce them.
        let counters = match candidates.first() {
            Some(ctx) => ctx.counters.all_for(id),
            None => std::collections::BTreeMap::new(),
        };
        Ok(crate::engine::DocCounters {
            found: false,
            counters,
        })
    }

    fn doc_get(&self, index: &str, id: &DocId) -> Result<Option<StoredDoc>> {
        let shards = self.shards(index)?;
        for ctx in shards.lookup_by_id(id)? {
            if let Some((version, mut source)) = ctx.docs.get(id)? {
                hide_unstored(ctx, &mut source);
                return Ok(Some(StoredDoc::new(id, version, source)));
            }
            // A miss in the store is not an answer when the store is a
            // bounded cache: the record may simply have been evicted. The
            // index carries body and version both, so it can rebuild it.
            if let Some((version, mut source)) = rebuild_from_index(ctx, id)? {
                hide_unstored(ctx, &mut source);
                return Ok(Some(StoredDoc::new(id, version, source)));
            }
        }
        Ok(None)
    }

    fn doc_mget(&self, index: &str, ids: &[DocId]) -> Result<Vec<Option<StoredDoc>>> {
        let shards = self.shards(index)?;
        if !shards.is_sharded() {
            let ctx = shards.at(0)?;
            return Ok(mget_with_fallback(ctx, ids)?
                .into_iter()
                .zip(ids)
                .map(|(rec, id)| rec.map(|(version, source)| StoredDoc::new(id, version, source)))
                .collect());
        }

        // Group the ids by the shard that can hold them, so each shard still
        // gets one batched lookup rather than one per id, then restore the
        // caller's order. Routing on a named field makes that grouping
        // impossible -- an id says nothing about where its document went --
        // and every shard sees every id.
        //
        // One bucket per shard of the index, and not per shard held here: a
        // shard's number is the index's, and counting only the local ones put
        // it past the end of the list on any node holding part of an index.
        let n = shards.parts.len();
        let mut buckets: Vec<Vec<(usize, DocId)>> = vec![Vec::new(); n];
        for (slot, id) in ids.iter().enumerate() {
            for ctx_i in shards.shard_indices_for_id(id) {
                buckets[ctx_i].push((slot, id.clone()));
            }
        }

        let mut out: Vec<Option<StoredDoc>> = (0..ids.len()).map(|_| None).collect();
        for (i, bucket) in buckets.into_iter().enumerate() {
            if bucket.is_empty() {
                continue;
            }
            let (slots, want): (Vec<usize>, Vec<DocId>) = bucket.into_iter().unzip();
            let ctx = shards.at(i)?;
            for (slot, rec) in slots.into_iter().zip(mget_with_fallback(ctx, &want)?) {
                if let Some((version, source)) = rec {
                    out[slot] = Some(StoredDoc::new(&ids[slot], version, source));
                }
            }
        }
        Ok(out)
    }

    fn snapshot(&self) -> Result<String> {
        use wagon_core::store::Snapshotter;
        let mut ids = Vec::new();
        for index in self.list_indices()? {
            let taken = self.while_open(&index, |shards| {
                let mut taken = Vec::new();
                for ctx in shards.all() {
                    // Read out of a bucket: the generation it came from is
                    // its snapshot already.
                    if ctx.follows_object() {
                        continue;
                    }
                    let id = ctx.snapshotter.snapshot(&Checkpoint::default())?;
                    taken.push(format!("{}:{}", ctx.name, id));
                }
                // Only now, and through the minimum over every shard: they
                // share the log, so the first one's snapshot says nothing
                // about what the next still needs from it.
                self.release_logs(shards)?;
                Ok(taken)
            });
            match taken {
                Ok(taken) => ids.extend(taken),
                // Deleted since it was listed.
                Err(WagonError::IndexNotFound(name)) if name == index => {}
                Err(e) => return Err(e),
            }
        }
        Ok(ids.join(","))
    }

    fn backup_to(
        &self,
        repo: &wagon_snapshot::repository::Repository,
        name: &str,
        scratch: &std::path::Path,
    ) -> Result<Vec<String>> {
        let mut done = Vec::new();
        // Snapshot first, so the backup carries the current state rather than
        // whatever the last scheduled snapshot happened to catch.
        self.snapshot()?;
        for ctx in self.all() {
            use wagon_core::store::Snapshotter as _;
            let id = ctx.snapshotter.list()?.pop().ok_or_else(|| {
                WagonError::Storage(format!("shard {} has no snapshot to back up", ctx.name))
            })?;
            let from = ctx.snapshotter.snapshot_path(&id).ok_or_else(|| {
                wagon_core::WagonError::Storage(format!(
                    "snapshot {id} has no local path to copy from"
                ))
            })?;
            // The repository decides where this lands and how it is made
            // visible. Locally that is a rename; on object storage it is an
            // upload ordered so the checkpoint goes last. Neither is this
            // function's business any more.
            let store = repo.store_for(&ctx.name, scratch)?;

            if store.list()?.iter().any(|existing| existing == name) {
                return Err(wagon_core::WagonError::AlreadyExists(format!(
                    "backup {name} of index {} already exists in this repository",
                    ctx.name
                )));
            }

            let staging = store.staging_dir(name)?;
            // A plain copy, not the hard-linking one: a repository is meant to be
            // on different storage, where a link is impossible, and sharing an
            // inode with the live index would defeat the point even where it is not.
            wagon_ingest::fsutil::copy_dir_all(&from, &staging)?;
            // The schema travels with the data. A snapshot holds the index,
            // the counters, the documents and the offsets -- everything
            // except what the fields mean, which lives in `schemas/` and is
            // never snapshotted because boot reads it from there. A backup
            // that left it behind could only be restored onto a cluster that
            // still had the index, which is the one case where a backup is
            // not needed.
            std::fs::write(
                staging.join(SCHEMA_FILE),
                serde_json::to_vec_pretty(ctx.schema.as_ref())
                    .map_err(|e| wagon_core::WagonError::Storage(e.to_string()))?,
            )?;
            wagon_ingest::fsutil::fsync_tree(&staging)?;
            store.publish(name, &staging)?;
            done.push(ctx.name.clone());
        }
        Ok(done)
    }

    fn data_dir(&self) -> Option<&std::path::Path> {
        Some(&self.opts.data_dir)
    }

    fn checkpoint(&self) -> Checkpoint {
        let mut offsets = BTreeMap::new();
        for ctx in self.all() {
            offsets.insert(
                ctx.name.clone(),
                ctx.streams.iter().map(|s| s.writer.next_offset()).sum(),
            );
        }
        Checkpoint {
            offsets,
            taken_at: now_ms(),
        }
    }

    fn last_snapshot(&self) -> SnapshotCoverage {
        let mut coverage = SnapshotCoverage::default();
        for ctx in self.all() {
            // The snapshot before the live position: a write landing between
            // the two reads makes the replay count high by one, never negative.
            let snapshot = ctx.snapshotter.last_checkpoint();
            let next = ctx.streams.iter().map(|s| s.writer.next_offset()).sum();
            coverage.add(&ctx.name, snapshot.as_ref(), next);
        }
        coverage
    }
}

/// The document id a write op names, where it names one.
/// Every shard's collection statistics, added together.
///
/// This is what lets a fanned-out search score as though the shards were one
/// index: a term's document frequency is its frequency across all of them, and
/// the collection size is their total. Scoring each shard against its own
/// slice instead would weigh the same term differently in each, and the merged
/// order would be meaningless.
struct SummedStats {
    searchers: Vec<tantivy::Searcher>,
}

impl tantivy::query::Bm25StatisticsProvider for SummedStats {
    fn total_num_tokens(&self, field: tantivy::schema::Field) -> tantivy::Result<u64> {
        self.searchers
            .iter()
            .try_fold(0u64, |acc, s| s.total_num_tokens(field).map(|n| acc + n))
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.searchers
            .iter()
            .try_fold(0u64, |acc, s| s.total_num_docs().map(|n| acc + n))
    }

    fn doc_freq(&self, term: &tantivy::Term) -> tantivy::Result<u64> {
        self.searchers
            .iter()
            .try_fold(0u64, |acc, s| s.doc_freq(term).map(|n| acc + n))
    }
}

/// How a term is named between nodes: its field and its value bytes, base64
/// so they survive JSON.
///
/// Field and value are kept separate rather than using the whole serialized
/// term, which tantivy deprecated for exactly the reason that would have
/// bitten here: its layout is internal and free to change between versions,
/// and a key that changed shape would silently stop matching, which looks
/// like statistics that are merely absent rather than a bug.
fn term_key(term: &tantivy::Term) -> String {
    use base64::Engine as _;
    format!(
        "{}:{}",
        term.field().field_id(),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(term.serialized_value_bytes())
    )
}

/// Statistics the coordinator collected, with this node's own as a fallback.
///
/// The fallback is not a nicety. A `fuzzy` or `regexp` query does not know
/// its terms until it reads a segment's dictionary, so the coordinator could
/// not have asked for them and they are absent from `supplied`. Answering 0
/// for an absent term would tell BM25 the term appears in no document at
/// all, which is the rarest a term can be: those terms would dominate every
/// score. Falling back to what this node holds gives them Elasticsearch's
/// per-shard answer, which is the honest worst case and the one Wagon is
/// already better than everywhere a term can be named up front.
struct ServedStats {
    supplied: ClusterStats,
    local: SummedStats,
}

impl tantivy::query::Bm25StatisticsProvider for ServedStats {
    fn total_num_tokens(&self, field: tantivy::schema::Field) -> tantivy::Result<u64> {
        match self.supplied.field_tokens.get(&field.field_id()) {
            Some(n) => Ok(*n),
            None => self.local.total_num_tokens(field),
        }
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        // Always supplied, and always the whole cluster: the coordinator
        // counts every node whatever the query was.
        if self.supplied.total_docs > 0 {
            return Ok(self.supplied.total_docs);
        }
        self.local.total_num_docs()
    }

    fn doc_freq(&self, term: &tantivy::Term) -> tantivy::Result<u64> {
        match self.supplied.doc_freq.get(&term_key(term)) {
            Some(n) => Ok(*n),
            None => self.local.doc_freq(term),
        }
    }
}

/// Where one write goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShardsFor {
    /// Exactly one shard, by index.
    One(usize),
    /// Every shard, because which one holds the document cannot be known from
    /// the operation alone. Only the shard that has it will do anything.
    Every,
}

/// The document id in any operation that names one.
///
/// Distinct from [`op_id`], which answers a different question: that one is
/// about which ids a write touches for precondition checks and deliberately
/// returns `None` for deletes. Routing needs the id whenever there is one.
fn write_op_id(op: &WriteOp) -> Option<&str> {
    match op {
        WriteOp::Index { doc, .. } => Some(doc.id.as_str()),
        WriteOp::Update { id, .. }
        | WriteOp::Delete { id, .. }
        | WriteOp::Counters { id, .. }
        | WriteOp::DocPut { id, .. }
        | WriteOp::DocDelete { id } => Some(id.as_str()),
        WriteOp::DeleteByQuery { .. } => None,
    }
}

/// The routing field's value, from whatever document the operation carries.
fn routing_value(op: &WriteOp, field: &str) -> Option<String> {
    let doc = match op {
        WriteOp::Index { doc, .. } => doc,
        // An upsert carries the document that would be created, which is the
        // only thing in an update that can say where it belongs.
        WriteOp::Update { upsert, .. } => upsert.as_ref()?,
        _ => return None,
    };
    doc.fields.get(field).and_then(scalar_as_routing_key)
}

/// A field value as a routing key. Only scalars: routing on a list would mean
/// a document belonging to several shards at once, which is not a document.
fn scalar_as_routing_key(v: &wagon_core::Value) -> Option<String> {
    match v {
        wagon_core::Value::Str(s) => Some(s.clone()),
        wagon_core::Value::I64(n) => Some(n.to_string()),
        wagon_core::Value::F64(n) => Some(n.to_string()),
        wagon_core::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn op_id(op: &WriteOp) -> Option<&str> {
    match op {
        WriteOp::Index { doc, .. } => Some(doc.id.as_str()),
        WriteOp::Update { id, .. } | WriteOp::DocPut { id, .. } => Some(id.as_str()),
        WriteOp::Delete { .. }
        | WriteOp::DocDelete { .. }
        | WriteOp::Counters { .. }
        | WriteOp::DeleteByQuery { .. } => None,
    }
}

/// The engine is shared by every request thread; hold the implementation to it.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync + 'static>() {}
    assert_send_sync::<TantivyEngine>();
};

/// A batched store read that falls back to the index for what the store has
/// evicted.
///
/// Every caller that reads bodies out of the document store needs this, and
/// this bug has now been written four separate times -- in `doc_get`, on the
/// write path, in `doc_mget`, and in the two search paths. They all ask the
/// same question and a bounded store gives them all the same misleading
/// answer, so they should all ask through here.
///
/// Costs nothing when the store is unbounded: the fallback loop does not run
/// because there are no misses that are not genuine absences.
/// Drop the fields the mapping marks `stored: false`.
///
/// `stored` is documented as *returned in `_source`*, and for a long time
/// it was not: the mapping recorded the flag, the document store kept the
/// body whole, and every read handed that whole body back. A field marked
/// unstored was searchable, as intended, and also returned, which is the
/// one thing the flag exists to prevent.
///
/// The store keeps the body whole on purpose -- `_update` rebuilds a
/// document from it, and a partial body would quietly drop fields on the
/// first update -- so the flag has to be applied on the way out. It is
/// applied here, where the two read paths meet, rather than at each of
/// the four places a body is turned into a response.
///
/// The id field is never hidden. It is the document's identity, it is
/// already echoed beside the body, and a caller that marked it unstored
/// meant "do not duplicate it", not "do not tell me which document this
/// is".
fn hide_unstored(ctx: &IndexCtx, json: &mut serde_json::Value) {
    let Some(map) = json.as_object_mut() else {
        return;
    };
    for f in &ctx.schema.fields {
        if !f.stored && f.name != ctx.schema.id_field {
            map.remove(&f.name);
        }
    }
}

/// The bodies of documents a search found.
///
/// The store is ahead of the index, so one deleted since the last commit is
/// found and has no body there. A hit without a `_source` breaks the client
/// that reads it, so it is given what the index stores, as the search saw it.
/// Nothing in that says whether one value was written alone or as a list; it
/// is given back alone, which is what it nearly always was.
fn bodies_found_by(
    ctx: &IndexCtx,
    reader: &wagon_index::IndexReader,
    ids: &[DocId],
) -> Result<Vec<Option<(wagon_core::Version, serde_json::Value)>>> {
    let mut found = mget_with_fallback(ctx, ids)?;
    for (record, id) in found.iter_mut().zip(ids) {
        if record.is_some() {
            continue;
        }
        let Some((doc, version, text)) = reader.get_document_rebuildable(id.as_str())? else {
            continue;
        };
        let whole = text.is_some();
        let mut body = sink::body_of(&doc, text)?;
        if let (false, Some(fields)) = (whole, body.as_object_mut()) {
            for value in fields.values_mut() {
                if let Some([_]) = value.as_array().map(Vec::as_slice) {
                    *value = value[0].take();
                }
            }
        }
        hide_unstored(ctx, &mut body);
        *record = Some((version.unwrap_or(1), body));
    }
    Ok(found)
}

fn mget_with_fallback(
    ctx: &IndexCtx,
    ids: &[DocId],
) -> Result<Vec<Option<(wagon_core::Version, serde_json::Value)>>> {
    let mut found = ctx.docs.mget(ids)?;
    if ctx.docs.is_bounded() {
        for (slot, rec) in found.iter_mut().enumerate() {
            if rec.is_none() {
                *rec = rebuild_from_index(ctx, &ids[slot])?;
            }
        }
    }
    for rec in found.iter_mut().flatten() {
        hide_unstored(ctx, &mut rec.1);
    }
    Ok(found)
}

/// Rebuild a document the store no longer holds, from the index.
///
/// Only reached when the store has a cap, because without one a miss
/// means the document does not exist and this would be a wasted index
/// lookup on every 404.
fn rebuild_from_index(
    ctx: &IndexCtx,
    id: &DocId,
) -> Result<Option<(wagon_core::Version, serde_json::Value)>> {
    if !ctx.docs.is_bounded() {
        return Ok(None);
    }
    // The reconstructed document is deliberately not used: it is the thing
    // that comes back with the wrong shape. The verbatim body below is.
    let Some((_doc, version, source)) = ctx.index.reader().get_document_rebuildable(id.as_str())?
    else {
        return Ok(None);
    };
    // A document written before the version column existed cannot be
    // rebuilt faithfully: reporting a version it never had would let a
    // compare-and-set succeed against a guess. Refusing is the only
    // honest answer, and it cannot happen on an index written by a
    // version of Wagon that has a cap to set.
    let Some(version) = version else {
        return Err(WagonError::Storage(format!(
            "document `{id}` was evicted from the store and the index \
             holds no version for it, so it predates the version column \
             and cannot be rebuilt: reindex, or run without a cap"
        )));
    };
    // The verbatim body when the index kept one, which it does whenever the
    // store may evict. Rebuilding from typed fields instead would return a
    // one-element array where a scalar went in -- every field imported from
    // an OpenSearch mapping may hold an array -- so `_source` would change
    // shape depending on whether the document was still cached.
    let source = match source {
        Some(text) => serde_json::from_str(&text).map_err(|e| {
            WagonError::Storage(format!("stored body for `{id}` is not valid JSON: {e}"))
        })?,
        None => {
            return Err(WagonError::Storage(format!(
                "document `{id}` was evicted but the index holds no body for \
                 it, so it was written before this index could evict: \
                 reindex, or run without a cap"
            )))
        }
    };
    Ok(Some((version, source)))
}

/// What happens to a write a deposed leader accepts.
///
/// These live in the crate rather than in `tests/` because reaching the
/// situation needs the shared log itself: a record from a newer leadership
/// has to be in it, and this node has to have read it. On a real cluster
/// that comes from another node; here it is appended directly, which is the
/// same thing as far as every applier is concerned -- the log is the only
/// channel between them.
#[cfg(test)]
mod fencing_tests {
    use super::*;
    use wagon_core::doc::Document;
    use wagon_core::schema::FieldDef;
    use wagon_core::SearchRequest;
    use wagon_ingest::now_ms;

    fn keyword(name: &str) -> FieldDef {
        FieldDef {
            name: name.into(),
            ftype: FieldType::Keyword { lowercase: false },
            stored: true,
            indexed: true,
            fast: true,
            multi: false,
        }
    }

    fn schema() -> IndexSchema {
        IndexSchema {
            streaming: None,
            analyzers: Vec::new(),
            name: "t".into(),
            id_field: "id".into(),
            fields: vec![keyword("id")],
            counters: Vec::new(),
            commit_interval_ms: 10,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        }
    }

    fn opts(dir: &std::path::Path) -> EngineOptions {
        EngineOptions {
            data_dir: dir.to_path_buf(),
            snapshot_interval: None,
            node_id: "node-a".into(),
            role: Role::Leader,
            ..Default::default()
        }
    }

    fn index(id: &str) -> WriteOp {
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), Value::Str(id.to_string()));
        WriteOp::Index {
            doc: Document {
                id: DocId::from(id.to_string()),
                fields,
            },
            if_version: None,
        }
    }

    fn match_all() -> SearchRequest {
        SearchRequest {
            rerank: None,
            index: "t".into(),
            query: Query::MatchAll,
            from: 0,
            size: 50,
            sort: Vec::new(),
            collapse: None,
            aggs: Default::default(),
            source: Vec::new(),
            source_exclude: Vec::new(),
            params: Default::default(),
            timeout_ms: None,
            track_total_hits: false,
            routing: None,
            cursor: None,
            highlight: None,
            search_after: Vec::new(),
            post_filter: None,
        }
    }

    fn settle(engine: &TantivyEngine) {
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
            engine.commit_tick();
        }
    }

    /// Put a record from a newer leadership into the shared log and let this
    /// node's writer read it, which is exactly what a promotion elsewhere
    /// looks like from here.
    fn a_newer_leader_writes(engine: &TantivyEngine, id: &str, epoch: Epoch) {
        let shards = engine.shards("t").expect("shards");
        let ctx = shards.at(0).expect("shard 0");
        let stream = &ctx.streams[0];
        let guard = stream.shared.write_lock.lock();
        let mut event = WriteEvent {
            offset: 0,
            index: ctx.name.clone(),
            ts: now_ms(),
            op: index(id),
            epoch,
        };
        let at = stream.shared.log.append(&mut event).expect("append");
        stream
            .shared
            .log
            .sync()
            .expect("the record has to survive the restart");
        stream
            .writer
            .apply_after_foreign(&event, at)
            .expect("the newer leader's own write applies");
        drop(guard);
    }

    #[test]
    fn a_fenced_write_is_refused_rather_than_acknowledged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(opts(dir.path())).expect("open");
        engine.create_index(schema()).expect("create index");
        engine.apply("t", index("one")).expect("write");

        a_newer_leader_writes(
            &engine,
            "from-the-new-leader",
            Epoch {
                at: 9,
                by: "node-b".into(),
            },
        );

        // This node has not been told anything and still believes it leads.
        let err = engine
            .apply("t", index("lost"))
            .expect_err("a fenced write must not be acknowledged");

        // 409, not 201 and not 500: the request is fine, this node is not.
        assert_eq!(err.status_code(), 409, "{err}");
        assert!(
            matches!(err, WagonError::NotLeader(_)),
            "a fenced write has to be its own kind of conflict, or a client \
             retries it here: {err:?}"
        );
        let msg = err.to_string();
        // The three things the caller cannot act on without.
        assert!(msg.contains("no longer the leader"), "{msg}");
        assert!(msg.contains("NOT applied"), "{msg}");
        assert!(msg.contains("Retry it against the current leader"), "{msg}");
        // And who superseded it, so an operator can find the other node.
        assert!(msg.contains("node-b"), "{msg}");

        settle(&engine);
        let out = engine.search(&match_all(), None).expect("search");
        assert_eq!(
            out.total, 2,
            "the fenced document must not be in the index either"
        );
    }

    #[test]
    fn a_fenced_bulk_run_refuses_every_operation_in_it() {
        // The run path is a separate one through `stamp_and_apply`, and a
        // bulk request is how most writes arrive.
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(opts(dir.path())).expect("open");
        engine.create_index(schema()).expect("create index");
        engine.apply("t", index("one")).expect("write");

        a_newer_leader_writes(
            &engine,
            "from-the-new-leader",
            Epoch {
                at: 9,
                by: "node-b".into(),
            },
        );

        let results = engine.apply_batch("t", vec![index("a"), index("b"), index("c")]);
        assert_eq!(results.len(), 3);
        for (i, r) in results.iter().enumerate() {
            match r {
                Ok(ack) => panic!("operation {i} was acknowledged: {ack:?}"),
                Err(e) => assert_eq!(e.status_code(), 409, "operation {i}: {e}"),
            }
        }
    }

    #[test]
    fn a_node_restarts_over_a_log_holding_fenced_records() {
        // Replay must treat a fenced record as the ordinary thing it is. If
        // the refusal added to the acknowledging path leaked into this one,
        // a node that had ever been fenced could never start again.
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let engine = TantivyEngine::open(opts(dir.path())).expect("open");
            engine.create_index(schema()).expect("create index");
            engine.apply("t", index("one")).expect("write");
            a_newer_leader_writes(
                &engine,
                "from-the-new-leader",
                Epoch {
                    at: 9,
                    by: "node-b".into(),
                },
            );
            // Refused now -- but the record is in the log all the same, and
            // that is what the restart has to read past.
            engine
                .apply("t", index("lost"))
                .expect_err("fenced, and the record is in the log");
            settle(&engine);
        }

        let engine = TantivyEngine::open(opts(dir.path()))
            .expect("a node must come up over a log holding fenced records");
        settle(&engine);
        let out = engine.search(&match_all(), None).expect("search");
        assert_eq!(
            out.total, 2,
            "replay must apply what stands and drop only what was fenced"
        );

        // And it is still usable: the fence is where the log ends, not one
        // short of it, so the next write is not refused as a gap.
        a_newer_leader_writes(
            &engine,
            "later",
            Epoch {
                at: 20,
                by: "node-b".into(),
            },
        );
        settle(&engine);
        assert_eq!(engine.search(&match_all(), None).expect("search").total, 3);
    }

    /// The sharded version: a newer leadership writes once to every shard,
    /// which is what makes every writer on the shared log aware of it.
    fn a_newer_leader_takes_over_every_shard(engine: &TantivyEngine, epoch: &Epoch) {
        let shards = engine.shards("t").expect("shards");
        let parts = shards.led();
        let shared = parts[0].streams[0].shared.clone();
        let guard = shared.write_lock.lock();
        let mut start = None;
        let mut end = 0;
        for (n, part) in parts.iter().enumerate() {
            let mut event = WriteEvent {
                offset: 0,
                index: part.name.clone(),
                ts: now_ms(),
                op: index(&format!("theirs-{n}")),
                epoch: epoch.clone(),
            };
            let at = shared.log.append(&mut event).expect("append");
            let from = *start.get_or_insert(at);
            part.streams[0]
                .writer
                .apply_after_foreign(&event, from)
                .expect("the newer leader's own writes apply");
            end = at + 1;
        }
        for part in &parts {
            part.streams[0].writer.skip_to(end);
        }
        shared.log.sync().expect("sync");
        drop(guard);
    }

    #[test]
    fn a_fenced_shard_does_not_turn_the_next_write_into_a_gap() {
        // The shards of an index share one log, so a record appended for one
        // of them has to move every other shard's fence too -- and that is
        // true of a record whose operation was refused, because the record
        // is in the log either way. Derive "where the log reached" from the
        // acknowledgement and a fenced run moves nobody, so the *next* run
        // looks like a gap to whichever shard did not own the last record,
        // and a 409 for one shard becomes a 500 for the one next door.
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(opts(dir.path())).expect("open");
        let mut sharded = schema();
        sharded.shards = 4;
        engine.create_index(sharded).expect("create index");

        let warm: Vec<WriteOp> = (0..20).map(|i| index(&format!("warm-{i}"))).collect();
        for (i, r) in engine.apply_batch("t", warm).into_iter().enumerate() {
            r.unwrap_or_else(|e| panic!("warm-up write {i}: {e}"));
        }

        a_newer_leader_takes_over_every_shard(
            &engine,
            &Epoch {
                at: 9_999,
                by: "node-b".into(),
            },
        );

        // Three runs, because the bug only shows from the second onwards:
        // within one run a writer is allowed to jump its fence over the
        // records its siblings just appended.
        for round in 0..3 {
            let ops: Vec<WriteOp> = (0..20).map(|i| index(&format!("r{round}-{i}"))).collect();
            for (i, r) in engine.apply_batch("t", ops).into_iter().enumerate() {
                match r {
                    Ok(ack) => panic!("round {round} op {i} was acknowledged: {ack:?}"),
                    Err(e) => assert_eq!(
                        e.status_code(),
                        409,
                        "round {round} op {i} should be a fenced write and nothing \
                         else: {e}"
                    ),
                }
            }
        }
    }

    #[test]
    fn a_fenced_delete_by_query_is_refused_on_every_shard() {
        // The third way into `stamp_and_apply`: an operation that has to be
        // appended once per shard. It must not be acknowledged either, and
        // it must leave every writer's fence where the log is -- the same
        // bookkeeping as the run above, on a different code path.
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(opts(dir.path())).expect("open");
        let mut sharded = schema();
        sharded.shards = 4;
        engine.create_index(sharded).expect("create index");

        let warm: Vec<WriteOp> = (0..20).map(|i| index(&format!("warm-{i}"))).collect();
        for (i, r) in engine.apply_batch("t", warm).into_iter().enumerate() {
            r.unwrap_or_else(|e| panic!("warm-up write {i}: {e}"));
        }

        a_newer_leader_takes_over_every_shard(
            &engine,
            &Epoch {
                at: 9_999,
                by: "node-b".into(),
            },
        );

        for round in 0..3 {
            let err = engine
                .apply(
                    "t",
                    WriteOp::DeleteByQuery {
                        query: Query::MatchAll,
                    },
                )
                .expect_err("a fenced delete by query must not be acknowledged");
            assert_eq!(err.status_code(), 409, "round {round}: {err}");
        }

        // The documents are all still there: a fenced delete deletes nothing.
        settle(&engine);
        assert_eq!(
            engine.search(&match_all(), None).expect("search").total,
            24,
            "20 warm-up documents and one per shard from the newer leader"
        );
    }

    #[test]
    fn an_unfenced_leader_is_untouched() {
        // The case that must not regress: no epoch anywhere, every write
        // acknowledged, which is every single-writer deployment.
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(opts(dir.path())).expect("open");
        engine.create_index(schema()).expect("create index");
        for i in 0..10 {
            engine
                .apply("t", index(&format!("doc-{i}")))
                .unwrap_or_else(|e| panic!("write {i} was refused: {e}"));
        }
        settle(&engine);
        assert_eq!(engine.search(&match_all(), None).expect("search").total, 10);
    }
}
