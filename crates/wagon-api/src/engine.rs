//! The seam between the HTTP layer and the engine.
//!
//! Every route handler is written against [`Engine`]. The crates that will back
//! it (`wagon-index`, `wagon-counters`, `wagon-docstore`, `wagon-query`,
//! `wagon-collect`, `wagon-ingest`, `wagon-snapshot`, `wagon-expr`) are being built
//! concurrently, so this trait is deliberately small and the mapping onto them is
//! spelled out per method. [`crate::MemEngine`] implements it in memory today and
//! keeps the HTTP layer testable and the server runnable.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;
use wagon_core::event::Checkpoint;
use wagon_core::query::Query;
use wagon_core::search::{SearchRequest, SearchResponse};
use wagon_core::store::EvalContext;
use wagon_core::suggest::{Candidates, TermSuggest};
use wagon_core::{DocId, IndexSchema, LogOffset, Result, Value, Version, WagonError, WriteEvent};

/// Outcome of a write, as the single writer acked it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteAck {
    /// Log position the writer assigned. `?refresh=wait_for` waits for this.
    pub offset: LogOffset,
    /// Document-store version after the write, where one applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// [`wagon_core::version::seq`] of the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// True when the write created a document that did not exist.
    pub created: bool,
}

/// One document's counters, read back.
///
/// `found` and `counters` answer different questions and both are needed.
/// `counters` is what the scoring loop sees, so a declared counter nobody has
/// written is present at its default; `found` says whether the document has a
/// counter record at all, which is the only way to tell "never written" from
/// "written back to its default".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DocCounters {
    pub found: bool,
    pub counters: BTreeMap<String, Value>,
}

/// Result of `PUT /v1/indices/{index}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    /// The index did not exist and was created.
    Yes,
    /// The index already existed with an identical schema; nothing changed.
    AlreadyIdentical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexStats {
    pub num_docs: u64,
    pub num_doc_store_records: u64,
    pub num_counter_records: u64,
    /// Last log offset applied by the writer.
    pub last_offset: LogOffset,
    /// Last offset visible to readers. Lags `last_offset` between commits.
    pub committed_offset: LogOffset,
    /// Document-store reads answered from memory since the process started.
    #[serde(default)]
    pub doc_store_hits: u64,
    /// Document-store reads that were not, and had to be rebuilt from the
    /// index.
    ///
    /// With `--doc-cache-entries` or `--doc-cache-bytes` set this is the
    /// cache miss count and the number to watch when sizing one. Without a
    /// cap it counts reads for documents that do not exist. Monotonic:
    /// take two readings and subtract.
    #[serde(default)]
    pub doc_store_misses: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexInfo {
    pub schema: IndexSchema,
    pub stats: IndexStats,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnalyzeRequest {
    pub text: String,
    /// Analyze as this field would be analyzed.
    #[serde(default)]
    pub field: Option<String>,
    /// Or name an analyzer directly. `field` wins if both are given.
    #[serde(default)]
    pub analyzer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyzeToken {
    pub token: String,
    pub start_offset: usize,
    pub end_offset: usize,
    pub position: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyzeResponse {
    pub analyzer: String,
    pub tokens: Vec<AnalyzeToken>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainRequest {
    pub id: DocId,
    #[serde(default = "default_match_all")]
    pub query: Query,
    #[serde(default)]
    pub params: BTreeMap<String, Value>,
}

fn default_match_all() -> Query {
    Query::MatchAll
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainResponse {
    pub id: DocId,
    pub matched: bool,
    pub score: f32,
    /// Tree of contributions. Shape mirrors the query tree.
    pub explanation: serde_json::Value,
}

/// A document as the doc store holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredDoc {
    pub id: DocId,
    /// How many times it has been written since it was made.
    pub version: u64,
    /// [`wagon_core::version::seq`] of the same.
    pub seq: u64,
    pub source: serde_json::Value,
}

impl StoredDoc {
    pub fn new(id: &DocId, version: Version, source: serde_json::Value) -> Self {
        StoredDoc {
            id: id.clone(),
            version: wagon_core::version::revision(version),
            seq: wagon_core::version::seq(version),
            source,
        }
    }
}

/// Which history the contents of a shard belong to.
///
/// A copy is kept up to date by offset, and an offset means something only
/// within one history. A shard whose leadership moved, whose index was deleted
/// and made again, or that was restored from a backup has a new one, and a copy
/// of the old one is not some way behind it: it is a copy of something else.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Lineage {
    pub id: String,
    /// Whether the leader's log began with this history. If not, the shard had
    /// contents before the first record of it, and a copy cannot be made from
    /// the log alone.
    pub whole: bool,
}

/// What the sender of a push says about the fields of its index.
#[derive(Debug, Clone, Copy, Default)]
pub struct SenderFields<'a> {
    /// [`fields_digest`](wagon_core::IndexSchema::fields_digest). Absent from
    /// a node older than this, which is taken at its word.
    pub digest: Option<&'a str>,
    /// The fields themselves, where they were sent.
    pub fields: Option<&'a [wagon_core::schema::FieldDef]>,
}

impl SenderFields<'_> {
    /// Whether a document that fits the sender's index is known to fit `here`.
    pub fn fit(&self, here: &wagon_core::IndexSchema) -> bool {
        self.digest
            .is_none_or(|theirs| here.fields_digest() == theirs)
            || self.fields.is_some_and(|theirs| here.has_fields(theirs))
    }
}

/// How far a copy of a shard has got.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CopyAt {
    /// The offset it wants next.
    pub next: wagon_core::LogOffset,
    /// `None` for a shard from before this was recorded.
    pub lineage: Option<Lineage>,
    /// Whether it holds nothing and never has.
    pub empty: bool,
}

/// What a leader has to bring copies up to date with.
#[derive(Debug, Clone)]
pub struct Feed {
    pub shards: BTreeMap<usize, Option<Lineage>>,
    /// The first offset the log still has.
    pub start: wagon_core::LogOffset,
    /// One past the last.
    pub end: wagon_core::LogOffset,
}

impl Feed {
    /// Whether the log from `at.next` turns that copy into this shard.
    pub fn reaches(&self, shard: usize, at: &CopyAt) -> bool {
        let Some(lineage) = self.shards.get(&shard) else {
            return false;
        };
        let same = *lineage == at.lineage;
        // Past the end: this node's log lost its last records in a power cut
        // after sending them. The next ones will have the same offsets, and
        // the copy would take them for ones it has.
        (same || self.starts(shard, at)) && (self.start..=self.end).contains(&at.next)
    }

    /// Whether that copy is a new one, and the log goes back to the beginning.
    pub fn starts(&self, shard: usize, at: &CopyAt) -> bool {
        let whole = matches!(self.shards.get(&shard), Some(Some(l)) if l.whole);
        whole && at.empty && at.next == 0 && self.start == 0
    }
}

/// A shard's contents, ready to be sent.
#[derive(Debug)]
pub struct StagedCopy {
    pub dir: std::path::PathBuf,
    pub manifest: crate::relocate::Manifest,
    pub lineage: Option<Lineage>,
}

/// One index's shards and where their copies are meant to be.
#[derive(Debug, Clone, serde::Serialize)]
pub struct IndexCensus {
    pub index: String,
    /// One entry per shard, each naming every node holding a copy, the one
    /// leading it first. Empty for an index that names no nodes, which is
    /// wholly this node's.
    pub shards: Vec<Vec<String>>,
}

/// What came of asking a node to take over the shards of one that is gone.
///
/// Both halves are reported, because the useful answer to "did the failover
/// work" is usually in the half that did not move.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Promotion {
    pub promoted: Vec<Promoted>,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Promoted {
    pub index: String,
    pub shard: usize,
    /// The node that was leading this shard and is now a follower of it. It
    /// keeps its copy: a demoted leader is not a lost one.
    pub from: String,
    /// The leadership the promoted node will stamp its writes with: the log
    /// offset it claimed at, and the node that claimed it. A write carrying
    /// a lower epoch is fenced, which is what stops a leader that comes back
    /// from the dead from carrying on where it left off.
    pub epoch: wagon_core::Epoch,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Skipped {
    pub index: String,
    pub shard: usize,
    pub reason: String,
}

/// Everything the HTTP layer needs from the engine.
///
/// Implementations are the single writer plus the read path; handlers never see
/// an index, a reader or a collector.
pub trait Engine: Send + Sync + 'static {
    /// False until the snapshot is restored and the WAL tail replayed.
    /// `/readyz` is exactly this.
    fn ready(&self) -> bool;

    fn list_indices(&self) -> Result<Vec<String>>;

    /// Wiring: `WagonIndex::open(dir.join(name), schema)` plus a counter store and
    /// a doc store for the same index.
    fn create_index(&self, schema: IndexSchema) -> Result<Created>;

    fn index_info(&self, index: &str) -> Result<IndexInfo>;

    /// An index's schema on its own, with no statistics.
    ///
    /// Distinct from [`Self::index_info`] because that reports what the
    /// index holds, which means reading every shard, which a node holding
    /// some of them cannot do. The schema is a file; every node that places
    /// a shard here has the whole of it.
    fn schema_of(&self, index: &str) -> Result<IndexSchema> {
        Ok(self.index_info(index)?.schema)
    }

    /// Accept another node's placement for an index already here.
    ///
    /// Only the placement: every other part of the incoming schema must
    /// match what this node already holds, and a request that changes a
    /// field is refused rather than applied. A node that accepted arbitrary
    /// schema edits from a peer would be a node any peer could rewrite.
    fn adopt_placement(&self, index: &str, _incoming: IndexSchema) -> Result<()> {
        Err(wagon_core::WagonError::BadRequest(format!(
            "index `{index}` does not place its shards across nodes, so there is \
             no placement to adopt."
        )))
    }

    /// Add fields to an existing index's schema, keeping every document.
    ///
    /// A field cannot be bolted onto an index that is already built: the
    /// documents already written know nothing about it, and an inverted index
    /// cannot be told about a term after the fact. So this rebuilds the index
    /// from the documents it is holding and swaps the result in.
    ///
    /// It exists because a mapping grows. An application that adds a field
    /// should not have to tear its index down and load it again from the system
    /// of record, and an Elasticsearch client that relies on dynamic mapping
    /// cannot write its first document without it.
    ///
    /// Adding a field that is already declared **identically** does nothing and
    /// succeeds, so that a caller may ask without checking first. Declaring an
    /// existing name *differently* is refused: that is a change of meaning for
    /// data already written, and re-reading it under the new type would be a
    /// guess.
    fn add_fields(&self, index: &str, fields: Vec<wagon_core::schema::FieldDef>) -> Result<()>;

    fn delete_index(&self, index: &str) -> Result<()>;

    /// Append one write to the log and apply it. Wiring: `wagon_ingest::Wal::append`
    /// then `wagon_ingest::Writer::apply`.
    fn apply(&self, index: &str, op: wagon_core::WriteOp) -> Result<WriteAck>;

    /// Apply a run of writes in order, returning one result per operation.
    ///
    /// The ops still apply one at a time, in the order given, and each sees
    /// what the ones before it did -- an index followed by an update of the
    /// same document behaves exactly as two separate calls. What a batch saves
    /// is the per-operation overhead around that work: taking the index's write
    /// lock, taking the log's lock, and pushing the log's buffer to the OS.
    /// Those are paid once for the run instead of once per document.
    ///
    /// An operation that fails does not stop the ones after it; its `Err` sits
    /// at its own position, which is what the bulk API reports per item.
    ///
    /// Defaulted to a loop, so an engine with no batching of its own -- the
    /// in-memory reference -- keeps working and simply saves nothing.
    fn apply_batch(&self, index: &str, ops: Vec<wagon_core::WriteOp>) -> Vec<Result<WriteAck>> {
        ops.into_iter().map(|op| self.apply(index, op)).collect()
    }

    /// Whether this node accepts writes, and under which leadership.
    ///
    /// Defaulted so that an engine with no notion of replication -- the
    /// in-memory reference -- does not have to pretend to have one. It is
    /// always the writer.
    fn leadership(&self) -> crate::tantivy_engine::Leadership {
        crate::tantivy_engine::Leadership {
            role: crate::tantivy_engine::Role::Leader,
            epoch: wagon_core::Epoch::none(),
        }
    }

    /// Take leadership. See `TantivyEngine::promote`.
    fn promote(&self) -> Result<crate::tantivy_engine::Leadership> {
        Err(wagon_core::WagonError::BadRequest(
            "this engine has no shared log, so there is nothing to take leadership of".into(),
        ))
    }

    /// Give it up. See `TantivyEngine::demote`.
    fn demote(&self) -> Result<crate::tantivy_engine::Leadership> {
        Err(wagon_core::WagonError::BadRequest(
            "this engine has no shared log to follow".into(),
        ))
    }

    /// Apply an event read back from the log during replay: no re-logging, no new
    /// offset. Wiring: `wagon_ingest::Writer::apply`.
    fn replay(&self, event: &WriteEvent) -> Result<()>;

    /// Force a commit so readers see everything written so far.
    /// Wiring: `WagonIndex::commit`.
    fn refresh(&self, index: &str) -> Result<()>;

    /// Block until readers can see `offset`. Wiring: `wagon_ingest::wait_for_offset`.
    fn wait_for_offset(&self, index: &str, offset: LogOffset, timeout_ms: u64) -> Result<()>;

    /// Wiring: `wagon_query::compile` + `wagon_collect` collectors over a reader.
    /// `deadline` is `SearchRequest::timeout_ms` resolved to an instant;
    /// implementations stop collecting at it and set `timed_out`.
    fn search(&self, req: &SearchRequest, deadline: Option<Instant>) -> Result<SearchResponse>;

    fn count(&self, index: &str, query: &Query) -> Result<usize>;

    /// The base URL of the node holding the shard a request routes to, or
    /// `None` when this node holds it and can answer.
    ///
    /// This is how an engine that knows nothing about the network tells the
    /// HTTP layer, which does, where to send a request it cannot answer. An
    /// engine with no notion of placement says `None` to everything, which is
    /// the right answer for one: every shard it has is its own.
    ///
    /// `routing` is the request's routing key. Without one there is usually
    /// no single shard and so no single node, and this says `None` -- the
    /// request then fails in the engine with an error explaining that it
    /// needed every shard, which is more useful than forwarding it somewhere
    /// that would say the same thing.
    fn route_to_peer(&self, _index: &str, _routing: Option<&str>) -> Result<Option<String>> {
        Ok(None)
    }

    /// The nodes to ask for what one shard holds, in the order to ask them:
    /// the one leading it, and then the others in case it does not answer.
    /// `None` is this node.
    ///
    /// `routing` names the shard, as in [`route_to_peer`](Self::route_to_peer).
    fn readers_of(&self, _index: &str, _routing: &str) -> Result<Vec<Option<String>>> {
        Ok(vec![None])
    }

    /// The base URLs of nodes holding replicas of shards this node is
    /// primary for.
    ///
    /// These are the nodes a write has to reach before it is acknowledged,
    /// which is the whole of what makes a replica worth having.
    fn replication_peers(&self, _index: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// The names of this node's own write streams for an index.
    fn log_streams(&self, _index: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Up to `max` events from this node's log for an index, from `from`.
    ///
    /// This is how a replica is both fed and caught up: there is one path,
    /// so the code that recovers a replica that missed a write is the same
    /// code that sends it the next one, and cannot rot separately.
    fn log_batch(
        &self,
        _index: &str,
        _stream: &str,
        _from: wagon_core::LogOffset,
        _max: usize,
    ) -> Result<Vec<wagon_core::WriteEvent>> {
        Ok(Vec::new())
    }

    /// Apply another node's events to the replicas of its shards held here,
    /// and say which offset is wanted next.
    ///
    /// The returned offset is the answer to "what should you send me", and
    /// it is authoritative: the sender's idea of where a replica is up to is
    /// only ever a guess, and this is how the guess is corrected. An event
    /// already applied is dropped by the writer's own fence; a gap is
    /// refused rather than skipped, and the offset returned is what closes
    /// it.
    ///
    /// `only` names the shards the events are for. The others wait for a copy
    /// of the whole shard, and the log has nothing for them.
    ///
    /// `None` when this node's copy lacks a field the sender's index has, or
    /// may lack one. Nothing was applied: a document with a field the copy
    /// does not know is one it would drop, and count as applied.
    #[allow(clippy::too_many_arguments)]
    fn apply_replicated(
        &self,
        index: &str,
        _from_node: &str,
        _stream: &str,
        _events: &[wagon_core::WriteEvent],
        _only: Option<&[usize]>,
        _under: &SenderFields<'_>,
        _refresh: bool,
    ) -> Result<Option<wagon_core::LogOffset>> {
        Err(wagon_core::WagonError::BadRequest(format!(
            "index `{index}` is not replicated on this node"
        )))
    }

    /// The base URLs of the nodes that may know a newer placement of this index,
    /// and whether the one here names them. A shard may have moved to a node it
    /// does not name.
    fn placement_peers(&self, _index: &str) -> Result<Vec<(String, bool)>> {
        Ok(Vec::new())
    }

    /// Where the copies this node keeps of `from_node`'s shards have got to on
    /// one of its write streams, by shard.
    fn copies_at(
        &self,
        _index: &str,
        _from_node: &str,
        _stream: &str,
    ) -> Result<BTreeMap<usize, CopyAt>> {
        Ok(BTreeMap::new())
    }

    /// What this node can feed a copy from: each shard it leads that `node`
    /// keeps a copy of, and what its log for the stream still holds.
    fn feeds(&self, index: &str, _node_url: &str, _stream: &str) -> Result<Feed> {
        Err(wagon_core::WagonError::BadRequest(format!(
            "index `{index}` is not replicated from this node"
        )))
    }

    /// Which record of a write stream the copies at `node_url` want next, so
    /// that the log is kept from there. `None` when that node does not answer,
    /// or wants nothing the log has: nothing is kept for it.
    fn copy_wants(
        &self,
        _index: &str,
        _node_url: &str,
        _stream: &str,
        _next: Option<wagon_core::LogOffset>,
    ) {
    }

    /// Say that a copy which holds nothing is a copy of `lineage`.
    fn start_copy(&self, index: &str, _shard: usize, _lineage: &Lineage) -> Result<()> {
        Err(wagon_core::WagonError::IndexNotFound(index.into()))
    }

    /// Give this node's copy of an index the fields its leader has.
    ///
    /// Nothing happens if it has them all, and others too. Fields are only
    /// ever added, so what was sent is then older than what is here: pushes
    /// overtake each other. A copy with fields its leader never had is one of
    /// another history, which the leader replaces whole.
    ///
    /// If its documents cannot be read under them, the copy is marked as one
    /// of nothing, and the leader sends all of it.
    fn follow_fields(
        &self,
        index: &str,
        _from_node: &str,
        _fields: Vec<wagon_core::schema::FieldDef>,
    ) -> Result<()> {
        Err(wagon_core::WagonError::IndexNotFound(index.into()))
    }

    /// Stage everything one led shard holds, to be sent to a node whose copy
    /// the log cannot bring up to date. The log keeps what comes after it
    /// until [`end_copy`](Self::end_copy).
    fn stage_copy(&self, index: &str, _shard: usize, _token: &str) -> Result<StagedCopy> {
        Err(wagon_core::WagonError::IndexNotFound(index.into()))
    }

    fn end_copy(&self, _index: &str, _token: &str) {}

    /// Replace this node's copy of a shard with what its leader sent.
    fn install_copy(
        &self,
        index: &str,
        _shard: usize,
        _from_node: &str,
        _lineage: Option<&Lineage>,
        _staged: &std::path::Path,
    ) -> Result<()> {
        Err(wagon_core::WagonError::IndexNotFound(index.into()))
    }

    /// Where every shard of every index on this node is meant to live.
    ///
    /// What an operator needs to answer "is anything one failure from being
    /// unreadable", which no other call can answer: a search reports what it
    /// could not reach, but only after something has already asked for it.
    /// Take over the shards of a node that is gone.
    ///
    /// Leadership is a fact recorded in the schema -- the first node listed
    /// for a shard leads it -- so taking over is a schema change, the same
    /// one an operator would make by hand, made by the node itself and
    /// propagated like any other. That is deliberate: it survives a restart,
    /// every node reads the same answer, and there is no second mechanism
    /// that could disagree with the first.
    ///
    /// What this does NOT do is decide whether the old leader is really
    /// gone. It cannot: a node that cannot reach another knows only that it
    /// cannot reach it. The caller establishes that, and the HTTP layer
    /// refuses to promote next to a leader it can still reach.
    fn take_over_shards(&self, index: &str, _shard: Option<usize>) -> Result<Promotion> {
        Err(wagon_core::WagonError::BadRequest(format!(
            "index `{index}` does not place its shards across nodes, so there is \
             no leadership to take over."
        )))
    }

    fn census(&self) -> Result<Vec<IndexCensus>> {
        Ok(Vec::new())
    }

    /// Every node this one is configured to talk to, by name and base URL.
    ///
    /// For the few requests that are about the cluster rather than an index,
    /// and so cannot work out who to ask from a placement.
    fn peer_nodes(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Rebuild an index from a backup, and open it.
    ///
    /// Returns the shards this node restored, which is empty when the
    /// placement in the backup names other nodes for all of them. Refuses an
    /// index that already exists here: swapping the files under an index
    /// that is being read from is a different and much harder problem than
    /// creating one, and getting it wrong costs data rather than uptime.
    fn restore_from(
        &self,
        _repo: &wagon_snapshot::repository::Repository,
        _name: &str,
        index: &str,
        _scratch: &std::path::Path,
    ) -> Result<Vec<usize>> {
        Err(wagon_core::WagonError::BadRequest(format!(
            "this engine cannot restore `{index}` from a backup"
        )))
    }

    /// Whether this index has shards on other nodes.
    ///
    /// Lets a caller keep one path for the ordinary case and reach for the
    /// splitting-and-forwarding one only when there is something to split.
    fn is_distributed(&self, _index: &str) -> bool {
        false
    }

    /// Whether answering this search needs other nodes.
    ///
    /// A routing key names exactly one shard. When that shard is on this
    /// node the whole answer is here, and asking every node for it is not
    /// just wasted work -- it lets an unrelated node being down fail a
    /// search this one could have answered alone. `route_to_peer` has
    /// already sent the request away if the shard is somewhere else, so a
    /// routing key still here means the shard is here.
    fn must_scatter(&self, index: &str, routing: Option<&str>) -> bool {
        let _ = routing;
        self.is_distributed(index)
    }

    /// The collection statistics of this node's shards of `index`, for the
    /// terms in `req`.
    ///
    /// The first half of a scatter-gather. The coordinator sums what every
    /// node reports and hands the total back in [`Engine::search_local`], so
    /// that each node scores against the whole cluster's numbers rather than
    /// its own slice -- see [`wagon_core::stats`] for why that matters and
    /// what it costs.
    /// `only` restricts the answer to those shard numbers; `None` means
    /// every shard this node holds. A replicated index must say which,
    /// because two nodes holding copies of the same shard would otherwise
    /// each report it and the sum would count those documents twice.
    fn local_term_stats(
        &self,
        _index: &str,
        _req: &wagon_core::SearchRequest,
        _only: Option<&[usize]>,
    ) -> Result<wagon_core::stats::ClusterStats> {
        Ok(wagon_core::stats::ClusterStats::default())
    }

    /// Search only the shards of this index that are on this node, scoring
    /// against `stats` when they are given, and return the best
    /// `from + size` hits *without* applying `from`.
    ///
    /// The paging is left undone because the coordinator must do it once
    /// over the merged hits: skipping `from` on each node would skip a
    /// different `from` on each.
    ///
    /// An engine with no notion of placement holds every shard it has, so
    /// the default is an ordinary search.
    /// `only` restricts the search to those shard numbers; `None` means
    /// every shard this node holds.
    fn search_local(
        &self,
        req: &wagon_core::SearchRequest,
        _stats: Option<&wagon_core::stats::ClusterStats>,
        _only: Option<&[usize]>,
        deadline: Option<Instant>,
    ) -> Result<LocalSearch> {
        Ok(LocalSearch {
            response: self.search(req, deadline)?,
            agg_fruits: None,
        })
    }

    /// Merge the aggregations of several [`Engine::search_local`] answers and
    /// render them: the second half of a search that spans nodes.
    fn merge_aggs(
        &self,
        _req: &wagon_core::SearchRequest,
        _parts: Vec<wagon_collect::AggFruits>,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
        Err(WagonError::Internal(
            "this engine does not split an index across nodes, so it has no parts to merge".into(),
        ))
    }

    /// Where each shard of this index can be read from, in preference
    /// order: `None` is this node, `Some(url)` a peer.
    ///
    /// Element `i` is shard `i`'s candidates. More than one means the shard
    /// is replicated and a search can go on when the first is unreachable.
    /// An empty list for a shard means nobody this node knows of holds it.
    fn shard_readers(&self, _index: &str) -> Result<Vec<Vec<Option<String>>>> {
        Ok(Vec::new())
    }

    /// The node that should apply one write, or `None` for this one.
    ///
    /// An error means the write cannot be placed at all -- it names no shard,
    /// or it names several and they are not all here -- and is the answer to
    /// give for that operation.
    fn route_op_to_peer(&self, _index: &str, _op: &wagon_core::WriteOp) -> Result<Option<String>> {
        Ok(None)
    }

    /// Open a scroll: a walk over a whole result set that keeps seeing the
    /// index as it was when the walk began. Returns the first page and the id
    /// the caller passes back to [`Engine::scroll_next`].
    ///
    /// This is not the same promise as a cursor. A cursor is stateless and
    /// refuses to resume once the index has committed, because it cannot say
    /// whether a document would be skipped or repeated. A scroll holds its
    /// point in time, so it can keep going -- and pays for it by holding the
    /// index files it started with.
    ///
    /// An engine that cannot hold a point in time refuses, rather than quietly
    /// walking an index that is moving underneath the walk.
    fn scroll_start(
        &self,
        _req: &SearchRequest,
        _ttl_ms: u64,
        _deadline: Option<Instant>,
    ) -> Result<(SearchResponse, String)> {
        Err(wagon_core::WagonError::BadRequest(
            "this engine cannot hold a point in time, so it has no scrolls. Page with \
             `search_after` and a cursor instead"
                .into(),
        ))
    }

    /// The next page of an open scroll. An exhausted scroll returns no hits;
    /// it stays open until it is cleared or expires, as OpenSearch's does.
    fn scroll_next(
        &self,
        _id: &str,
        _ttl_ms: u64,
        _deadline: Option<Instant>,
    ) -> Result<(SearchResponse, String)> {
        Err(wagon_core::WagonError::BadRequest(
            "this engine has no scrolls".into(),
        ))
    }

    /// Release a scroll and the index files it was holding. True if there was
    /// one to release.
    fn scroll_clear(&self, _id: &str) -> Result<bool> {
        Ok(false)
    }

    /// Release every open scroll, returning how many there were.
    fn scroll_clear_all(&self) -> Result<usize> {
        Ok(0)
    }

    /// Wiring: `wagon_analysis`'s analyzer registry.
    fn analyze(&self, index: &str, req: &AnalyzeRequest) -> Result<AnalyzeResponse>;

    /// The terms this node's shards hold near each word of each suggester's
    /// text. `only` names the shards to read, as in [`Engine::search_local`].
    ///
    /// Candidates and not suggestions: see [`wagon_core::suggest`] for why the
    /// choosing waits until every node has answered.
    fn suggest_local(
        &self,
        index: &str,
        specs: &BTreeMap<String, TermSuggest>,
        only: Option<&[usize]>,
    ) -> Result<BTreeMap<String, Vec<Candidates>>>;

    fn explain(&self, index: &str, req: &ExplainRequest) -> Result<ExplainResponse>;

    fn doc_get(&self, index: &str, id: &DocId) -> Result<Option<StoredDoc>>;

    fn doc_mget(&self, index: &str, ids: &[DocId]) -> Result<Vec<Option<StoredDoc>>>;

    /// One document's counters, as a query scoring that document would see
    /// them.
    ///
    /// Counters are the one part of a document that is written in place and
    /// never reindexed, so until this existed nothing could read one back: a
    /// client verifying a `_counters` write had to score a search against it
    /// or read an `_explain` tree, both of which answer a different question
    /// and both of which cost a query.
    ///
    /// The map holds every counter the index declares, each resolved exactly
    /// as the scoring loop resolves it -- a declared counter nobody has
    /// written reads as its default. `found` says whether the document has a
    /// counter record at all, which is the thing defaults would otherwise
    /// hide.
    ///
    /// Wiring: `CounterStore::has` and `CounterStore::all_for` on the shard
    /// that can hold the id.
    ///
    /// Required, not defaulted: an engine that cannot answer this should
    /// fail to compile rather than fail at runtime on a documented route.
    fn counters_get(&self, index: &str, id: &DocId) -> Result<DocCounters>;

    /// Take a snapshot of every store plus the log position.
    /// Wiring: `wagon_snapshot::LocalSnapshotter::snapshot`.
    fn snapshot(&self) -> Result<String>;

    /// Copy the newest snapshot of every index into `dest_root`, under `name`.
    ///
    /// Takes a snapshot first, so what is copied is current. The copy is what a
    /// *backup* is here, as distinct from the snapshot: a snapshot lives beside
    /// the data it protects and is what boot restores from, and a backup is a
    /// copy of one somewhere else. Keeping them distinct means a repository that
    /// is full, unmounted or misconfigured costs a backup and never the ability
    /// to restart.
    ///
    /// `scratch` is a local directory a remote repository may stage in before
    /// uploading. A filesystem repository ignores it and stages in place.
    ///
    /// Returns the index names backed up.
    fn backup_to(
        &self,
        _repo: &wagon_snapshot::repository::Repository,
        _name: &str,
        _scratch: &std::path::Path,
    ) -> Result<Vec<String>> {
        Err(wagon_core::WagonError::BadRequest(
            "this engine does not support backups".into(),
        ))
    }

    /// The data directory, so routes can find the repository registry.
    /// What this node calls itself. Used to mark a forwarded request so it
    /// is never forwarded twice, and to say which node refused something.
    fn node_id(&self) -> String {
        "wagon".to_string()
    }

    fn data_dir(&self) -> Option<&std::path::Path> {
        None
    }

    /// Offsets applied so far, for the next snapshot. This is the live log
    /// position; what a restart would resume from is [`Self::last_snapshot`].
    fn checkpoint(&self) -> Checkpoint;

    /// What the last published snapshot covers, for `/readyz` reporting.
    fn last_snapshot(&self) -> SnapshotCoverage;
}

/// How well recovery is covered: what the snapshots hold and what is left for
/// the log.
///
/// Keyed by physical shard, because each shard is snapshotted on its own. A
/// shard in `replay` and not in `offsets` has never been snapshotted, which is
/// a different fact from one snapshotted at offset zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotCoverage {
    /// The offset each shard's newest snapshot was taken at.
    pub offsets: BTreeMap<String, LogOffset>,
    /// When the *oldest* of those snapshots was taken, in epoch milliseconds.
    /// The oldest, because the question an operator is asking is how stale
    /// recovery could be. `null` when nothing has been snapshotted.
    pub taken_at: Option<i64>,
    /// Events a restart would replay from the log, for every shard here.
    pub replay: BTreeMap<String, u64>,
}

impl SnapshotCoverage {
    /// Add one shard: its newest snapshot, if any, and where its log is now.
    pub fn add(&mut self, shard: &str, snapshot: Option<&Checkpoint>, next: LogOffset) {
        // Summed over write streams, as `IndexStats::last_offset` is, so the
        // two can be read side by side.
        let covered = snapshot.map_or(0, |cp| cp.offsets.values().sum());
        self.replay
            .insert(shard.to_string(), next.saturating_sub(covered));
        if let Some(cp) = snapshot {
            self.offsets.insert(shard.to_string(), covered);
            self.taken_at = Some(self.taken_at.map_or(cp.taken_at, |t| t.min(cp.taken_at)));
        }
    }
}

/// The ordered write log. Appending assigns the offset; the writer then applies
/// the event. Wiring: `wagon_ingest::Wal`.
pub trait WriteLog: Send + Sync + 'static {
    /// Append and return the assigned offset. The event's own `offset` field is
    /// overwritten by the implementation.
    fn append(&self, event: &mut WriteEvent) -> Result<LogOffset>;

    /// Next offset that will be assigned.
    fn next_offset(&self) -> LogOffset;

    /// Flush to disk. Called before a snapshot and on graceful shutdown.
    fn sync(&self) -> Result<()>;
}

/// A log that discards. Used by in-memory deployments and tests.
#[derive(Debug, Default)]
pub struct NullLog {
    next: std::sync::atomic::AtomicU64,
}

impl WriteLog for NullLog {
    fn append(&self, event: &mut WriteEvent) -> Result<LogOffset> {
        let off = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        event.offset = off;
        Ok(off)
    }
    fn next_offset(&self) -> LogOffset {
        self.next.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn sync(&self) -> Result<()> {
        Ok(())
    }
}

/// Ranking and filter expressions. Wiring: `wagon_expr::Expr::compile`, with the
/// returned handle calling `Expr::eval_score` / `Expr::eval_bool`.
pub trait ExprEngine: Send + Sync + 'static {
    fn compile(&self, source: &str) -> Result<Box<dyn CompiledExpr>>;
}

pub trait CompiledExpr: Send + Sync {
    fn eval_score(&self, ctx: &dyn EvalContext) -> f64;
    fn eval_bool(&self, ctx: &dyn EvalContext) -> bool;
}

/// Placeholder until `wagon-expr` lands. Every compile fails with
/// `WagonError::Expr`, which the API turns into a 400 with a clear message rather
/// than a panic or a silently wrong score.
#[derive(Debug, Default)]
pub struct UnavailableExprEngine;

impl ExprEngine for UnavailableExprEngine {
    fn compile(&self, source: &str) -> Result<Box<dyn CompiledExpr>> {
        Err(WagonError::Expr(format!(
            "expression engine not wired in this build (wagon-expr); cannot compile {source:?}"
        )))
    }
}

/// One node's part of a search: its hits, and its aggregations not yet cut to
/// size. Reads as a plain [`SearchResponse`] to a node that knows no better.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalSearch {
    #[serde(flatten)]
    pub response: SearchResponse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agg_fruits: Option<wagon_collect::AggFruits>,
}

/// The order the parts of a search are merged in. A second ranking phase
/// replaces whatever order the first one had with its own scores.
pub(crate) fn merge_order(req: &wagon_core::SearchRequest) -> &[wagon_core::SortKey] {
    if req.rerank.is_some() {
        &[]
    } else {
        &req.sort
    }
}

/// `post_filter` is resolved into searches without one by the route, through
/// [`wagon_core::SearchRequest::split_post_filter`]. An engine handed one that
/// was not would return the documents it exists to leave out, so it says so.
pub(crate) fn refuse_unresolved_post_filter(req: &wagon_core::SearchRequest) -> Result<()> {
    if req.post_filter.is_some() {
        return Err(wagon_core::WagonError::BadRequest(
            "`post_filter` is not supported on this kind of search".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_fed_only_from_a_log_that_continues_it() {
        let named = |id: &str, whole| {
            Some(Lineage {
                id: id.into(),
                whole,
            })
        };
        let feed = |lineage, start, end| Feed {
            shards: [(0, lineage)].into(),
            start,
            end,
        };
        let at = |next, lineage, empty| CopyAt {
            next,
            lineage,
            empty,
        };
        let same = feed(named("x", false), 10, 20);
        for (next, reaches) in [(9, false), (10, true), (20, true), (21, false)] {
            assert_eq!(
                same.reaches(0, &at(next, named("x", false), false)),
                reaches
            );
        }
        assert!(!same.reaches(0, &at(15, named("y", false), false)));
        assert!(!same.reaches(0, &at(15, None, false)));
        assert!(!same.reaches(1, &at(15, named("x", false), false)));

        // A new copy starts from the beginning, where the log is all there is.
        assert!(feed(named("x", true), 0, 20).reaches(0, &at(0, None, true)));
        for (whole, start, empty) in [(false, 0, true), (true, 5, true), (true, 0, false)] {
            let feed = feed(named("x", whole), start, 20);
            assert!(!feed.reaches(0, &at(0, None, empty)));
        }
    }
}
