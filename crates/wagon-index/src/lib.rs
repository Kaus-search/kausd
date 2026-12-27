//! Tantivy index wrapper: schema translation, writer, commit cadence and atomic
//! reader swap.
//!
//! The public API below is fixed: other crates compile against it.
//!
//! # Shape
//!
//! [`WagonIndex`] owns one Tantivy index, its single writer and the current
//! reader. Writes are `delete_term(id)` + `add_document`, so an index is always an
//! upsert. Nothing is visible to readers until a commit; a background thread
//! commits every `IndexSchema::commit_interval_ms` when there is anything pending,
//! and [`WagonIndex::wait_for_commit`] forces one for read-your-writes.
//!
//! [`IndexReader`] is a point-in-time view: it holds a `tantivy::Searcher`
//! captured at a commit, plus the [`FieldMap`] and the Wagon schema. Cloning one is
//! an `Arc` bump, so a request takes a reader once and sees a consistent index for
//! its whole life, whatever the writer does meanwhile.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use parking_lot::{Condvar, Mutex, RwLock};
use tantivy::collector::TopDocs;
use tantivy::directory::{Directory, META_LOCK};
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, TantivyDocument};
use tantivy::tokenizer::TokenizerManager;
use tantivy::{DocAddress, Index, IndexWriter, Searcher, SegmentReader};
use wagon_core::event::UpdateOp;
use wagon_core::{DocId, Document, IndexSchema, Result, WagonError};

mod convert;
pub mod durability;
pub mod fastfields;
pub mod fields;
pub mod hnsw;
mod update;
pub mod vectors;

pub use convert::{instant, owned_to_value};
pub use durability::{discard_if_unsynced, unsynced_marker, Durability};
pub use fastfields::{FastColumn, SegmentFastFields};
pub use fields::{FieldMap, MappedField, SubField, ValueKind};
pub use vectors::VectorGraphs;

/// Writer heap. Tantivy splits this across its indexing threads, and needs at
/// least 15MB per thread, so this is sized for a machine-sized box rather than
/// tuned per index.
pub const DEFAULT_WRITER_HEAP_BYTES: usize = 128 * 1024 * 1024;

/// The least heap Tantivy will accept for one indexing thread, with a little
/// room above its own floor of 15 MiB so rounding cannot land underneath it.
const MIN_WRITER_HEAP_PER_THREAD: usize = 16 * 1024 * 1024;

/// Shards of the uncommitted-writes map. Enough that threads feeding one index
/// rarely meet; small enough that clearing them all on commit is nothing.
const PENDING_SHARDS: usize = 64;

/// One shard of the uncommitted-writes map. `None` against an id marks a
/// delete, which is not the same as the id being absent: absent means "ask the
/// committed index", `None` means "it is gone and the index has not caught up".
type PendingShard = Mutex<HashMap<DocId, Option<Document>>>;

/// Tantivy indexing threads.
///
/// Tantivy defaults to one per core, and **each one seals its own segment at
/// every commit**: on an eight-core machine a single commit could leave eight
/// segments where one would do. Measured, feeding documents fast enough to
/// engage them all left nine segments against three, and every query then paid
/// the per-segment overhead -- about 10% at p95, which does not come back,
/// because the merge policy does not consider segments in the same size tier
/// worth merging.
///
/// Two is enough to overlap analysis with serialisation and few enough that
/// commits stay tidy. The other reason to keep this small is the request path:
/// these threads compete with it for cores, and that competition is what makes
/// Wagon's tail latency spread under load.
pub const DEFAULT_WRITER_THREADS: usize = 2;

/// Knobs that are not part of the schema.
/// Everything an evicted document-store record needs to come back: the
/// document, the version it was written with, and the verbatim JSON body when
/// the index carries one. The last two are `None` on an index written before
/// the columns that hold them existed.
pub type Rebuildable = (Document, Option<u64>, Option<String>);

pub struct IndexOptions {
    pub writer_heap_bytes: usize,
    /// Tantivy indexing threads. See [`DEFAULT_WRITER_THREADS`].
    pub writer_threads: usize,
    /// Analyzers to register. `None` builds the standard registry from
    /// `wagon-analysis` on top of Tantivy's built-ins.
    pub tokenizers: Option<TokenizerManager>,
    /// Run the background committer. Turn it off to drive commits by hand, which
    /// is what the tests and the log-replay path want.
    pub background_commit: bool,
    /// Threads one search may spread its segments across.
    ///
    /// `1` keeps Tantivy's default single-threaded searcher: one query occupies
    /// one core, and the box's throughput comes from answering many queries at
    /// once. Above `1`, a single query fans its segments out across a pool, which
    /// cuts the latency of a query that touches many segments and costs cores that
    /// concurrent queries would otherwise have used.
    ///
    /// It is deliberately not the default. A loaded server has no spare cores to
    /// spend, and the engines Wagon is compared against answer one shard on one
    /// thread; turning this on quietly would make that comparison dishonest.
    pub search_threads: usize,
    /// Build HNSW graphs for `dense_vector` fields after each commit, on a
    /// thread of their own.
    ///
    /// On by default, and the thread is only spawned for an index that
    /// actually declares a vector field, so an index without one pays nothing.
    /// Turn it off to drive the builds by hand with
    /// [`WagonIndex::build_vector_graphs`], which is what a test that wants a
    /// graph to exist at a known moment needs -- a background build is by
    /// definition not finished when the commit returns.
    pub background_vector_graphs: bool,
    /// Whether a commit is also an fsync. See [`durability`] for the whole
    /// argument; the short version is that `OnDemand` is only correct for a
    /// shard whose contents can be rebuilt from a snapshot and a log, and that
    /// it leaves a marker on disk saying the directory must be discarded on
    /// the next boot.
    ///
    /// The default is `EveryCommit`, so an index opened by code that has not
    /// thought about recovery keeps Tantivy's own guarantees.
    pub durability: Durability,
}

impl Default for IndexOptions {
    fn default() -> Self {
        IndexOptions {
            writer_heap_bytes: DEFAULT_WRITER_HEAP_BYTES,
            writer_threads: DEFAULT_WRITER_THREADS,
            tokenizers: None,
            background_commit: true,
            search_threads: 1,
            background_vector_graphs: true,
            durability: Durability::EveryCommit,
        }
    }
}

/// Tokenizer manager holding Tantivy's built-ins plus every Wagon analyzer.
///
/// The built-ins stay because `raw` is used as the fast-field tokenizer for text
/// and keyword fields.
pub fn default_tokenizers() -> TokenizerManager {
    // Single point of contact with wagon-analysis: `tokenizer_manager` starts from
    // Tantivy's defaults and installs every Wagon analyzer over them.
    wagon_analysis::default_registry().tokenizer_manager()
}

/// One open index: a Tantivy index, its writer and the current reader.
pub struct WagonIndex {
    inner: Arc<Inner>,
    committer: Option<Committer>,
    graph_builder: Option<GraphBuilder>,
}

struct Inner {
    dir: PathBuf,
    schema: Arc<IndexSchema>,
    fields: Arc<FieldMap>,
    index: Index,
    /// Tantivy's `add_document`, `delete_term` and `delete_query` all take
    /// `&self`: they stamp the operation and hand it to the writer's own
    /// threads, so several callers may use them at once. Only `commit` needs
    /// `&mut`. A plain mutex here would serialise every write for the sake of
    /// commit alone, which is what used to hold indexing to one core's worth
    /// of work however many were free.
    ///
    /// `None` once the index is closed. See [`WagonIndex::close`].
    writer: RwLock<Option<IndexWriter<TantivyDocument>>>,
    tantivy_reader: tantivy::IndexReader,
    /// The analyzers this index was opened with. An index that defines
    /// analyzers of its own has its own set, so a query has to be compiled
    /// against *these* and not the process-wide defaults, or a field naming
    /// one of them would be analysed with a chain that does not exist here.
    tokenizers: TokenizerManager,
    current: ArcSwap<ReaderInner>,
    pending: AtomicU64,
    generation: AtomicU64,
    /// Documents written since the last commit, so a read-modify-write sees its
    /// own uncommitted writes. `None` marks a delete. Cleared on commit.
    ///
    /// Sharded by document id, and not for the usual reason. One mutex here is
    /// touched by every single indexed document -- and holds a clone of it --
    /// so it serialised writing however many threads were feeding the index.
    /// It was the last thing holding one index below what sixteen separate
    /// indices could do, since each of those had a map of its own.
    pending_docs: Box<[PendingShard]>,
    /// The HNSW graphs beside this index, or `None` when the schema declares
    /// no `dense_vector` field. `None` is not "graphs are off": it is "there
    /// is nothing a graph could be built over", and the query path reads it
    /// as "scan", which is the same answer either way.
    graphs: Option<Arc<VectorGraphs>>,
    /// Set by a commit that produced new segments, cleared by the builder
    /// thread when it has caught up. A flag rather than a queue because the
    /// work is always "build whatever is missing": two commits' worth of it
    /// is one pass, not two.
    graph_work: Mutex<bool>,
    graph_wake: Condvar,
    /// Set by `Drop`. Lives here rather than on the `GraphBuilder` because
    /// the build loop has to see it: a graph over a large segment takes
    /// minutes, and a shutdown that waited for the whole backlog would be a
    /// process that looks hung. Checked between one (segment, field) and the
    /// next, so a shutdown waits for at most one graph, not all of them.
    graph_stop: std::sync::atomic::AtomicBool,
}

struct Committer {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

/// The thread that turns sealed segments into HNSW graphs. Its stop flag is
/// `Inner::graph_stop`, which the build loop reads as it goes.
struct GraphBuilder {
    handle: Option<std::thread::JoinHandle<()>>,
}

/// A point-in-time reader. Queries run against one of these, so a request sees a
/// consistent view even while writes continue.
#[derive(Clone)]
pub struct IndexReader {
    pub(crate) inner: Arc<ReaderInner>,
}

/// The contents of an [`IndexReader`]. Opaque: reach it through `IndexReader`.
pub struct ReaderInner {
    searcher: Searcher,
    fields: Arc<FieldMap>,
    schema: Arc<IndexSchema>,
    tokenizers: TokenizerManager,
    generation: u64,
    graphs: Option<Arc<VectorGraphs>>,
}

impl WagonIndex {
    /// Open or create an index under `dir`.
    pub fn open(dir: &Path, schema: IndexSchema) -> Result<Self> {
        WagonIndex::open_with(dir, schema, IndexOptions::default())
    }

    /// Open or create an index with non-default writer or analyzer settings.
    pub fn open_with(dir: &Path, schema: IndexSchema, options: IndexOptions) -> Result<Self> {
        let fields = Arc::new(FieldMap::build(&schema)?);
        // An index may define analyzers of its own. They are built over the
        // built-in registry and installed before the tokenizers are handed
        // to Tantivy, so a field can name one exactly as it names a
        // built-in. A definition that does not build is an error here, at
        // open, rather than a field that quietly analyses with the wrong
        // chain and goes missing from results months later.
        let tokenizers = match options.tokenizers {
            Some(t) => t,
            // The common case: no analyzers of its own, so the shared
            // registry is used exactly as before.
            None if schema.analyzers.is_empty() => default_tokenizers(),
            None => {
                // A registry of this index's own. The default one is a
                // process-wide singleton, and two indices defining
                // `products` with different synonym lists would otherwise
                // overwrite each other -- whichever opened last deciding
                // what the other's queries expanded to.
                let registry = wagon_analysis::registry::AnalyzerRegistry::new();
                wagon_analysis::registry::register_index_analyzers(&registry, &schema.analyzers)?;
                registry.tokenizer_manager()
            }
        };

        std::fs::create_dir_all(dir)?;
        let directory = durability::open_directory(dir, options.durability)?;
        let mut index = Index::builder()
            .schema(fields.tantivy_schema().clone())
            .tokenizers(tokenizers.clone())
            .fast_field_tokenizers(tokenizers.clone())
            .open_or_create(directory)
            .map_err(tv)?;
        // `open_or_create` only installs the tokenizers on the create path, and
        // only the search ones on the open path. Set both, either way.
        index.set_tokenizers(tokenizers.clone());
        index.set_fast_field_tokenizers(tokenizers.clone());

        // `writer_with_num_threads`, not `writer`: the latter picks one thread
        // per core, and each thread seals a segment of its own at every commit.
        let threads = options.writer_threads.max(1);
        // Tantivy splits the heap evenly across its indexing threads and
        // refuses to start if a thread's share falls under its minimum. Asking
        // for more threads than the configured heap can feed used to fail at
        // startup with a message about an arena, which reads as a
        // misconfiguration rather than what it is: the heap, not the thread
        // count, is what needs to grow. Grow it here instead of refusing.
        let heap = options
            .writer_heap_bytes
            .max(threads.saturating_mul(MIN_WRITER_HEAP_PER_THREAD));
        if heap > options.writer_heap_bytes {
            tracing::info!(
                threads,
                asked_for = options.writer_heap_bytes,
                using = heap,
                "index writer heap raised to the minimum these threads need"
            );
        }
        let writer: IndexWriter<TantivyDocument> =
            index.writer_with_num_threads(threads, heap).map_err(tv)?;
        if options.search_threads > 1 {
            index
                .set_multithread_executor(options.search_threads)
                .map_err(tv)?;
        }
        let tantivy_reader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .map_err(tv)?;

        let schema = Arc::new(schema);
        // Only an index that declares a vector field gets a graph store, and
        // only one with a graph store gets a builder thread.
        let graphs = vectors::has_vector_fields(&fields).then(|| Arc::new(VectorGraphs::open(dir)));

        let current = ArcSwap::from_pointee(ReaderInner {
            searcher: tantivy_reader.searcher(),
            fields: fields.clone(),
            schema: schema.clone(),
            tokenizers: tokenizers.clone(),
            generation: 0,
            graphs: graphs.clone(),
        });

        let inner = Arc::new(Inner {
            dir: dir.to_path_buf(),
            schema,
            fields,
            index,
            writer: RwLock::new(Some(writer)),
            tantivy_reader,
            tokenizers,
            current,
            pending: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            pending_docs: (0..PENDING_SHARDS)
                .map(|_| Mutex::new(HashMap::new()))
                .collect(),
            graphs,
            graph_work: Mutex::new(false),
            graph_wake: Condvar::new(),
            graph_stop: std::sync::atomic::AtomicBool::new(false),
        });

        let committer = if options.background_commit && inner.schema.commit_interval_ms > 0 {
            Some(spawn_committer(&inner))
        } else {
            None
        };
        // Before the builder exists, not after: both sweep, and two sweeps at
        // once would have one of them deleting the half-written file the
        // other had just renamed away from.
        //
        // What it is for: a graph file whose segment the last run merged away,
        // and a `.building` file a crash left behind. Neither is ever read --
        // graphs are keyed by segment id, so a stale one is inert rather than
        // wrong -- but left alone they accumulate one file per segment the
        // index has ever had.
        if let Some(graphs) = &inner.graphs {
            graphs.sweep(inner.current.load().searcher.segment_readers());
        }

        // Kicked off at open, not only at commit: a process that restarts and
        // then serves reads would otherwise load each graph from disk inside
        // the first query that touched its segment -- several hundred
        // megabytes, on the request path, once per segment. The builder warms
        // them instead, and anything missing is built while it is there.
        *inner.graph_work.lock() = inner.graphs.is_some();
        let graph_builder = if options.background_vector_graphs && inner.graphs.is_some() {
            Some(spawn_graph_builder(&inner))
        } else {
            None
        };

        Ok(WagonIndex {
            inner,
            committer,
            graph_builder,
        })
    }

    /// The analyzers this index was opened with.
    ///
    /// A query must be compiled against these. An index defining analyzers
    /// of its own gets its own set, and the process-wide defaults do not
    /// contain them.
    pub fn tokenizers(&self) -> &TokenizerManager {
        &self.inner.tokenizers
    }

    pub fn schema(&self) -> &IndexSchema {
        &self.inner.schema
    }

    /// Name -> `tantivy::schema::Field` resolution. The query and collector
    /// layers hold on to this.
    pub fn fields(&self) -> &Arc<FieldMap> {
        &self.inner.fields
    }

    /// The underlying Tantivy index, for code that needs a `Searcher`-free
    /// handle (snapshots, segment metadata, merges).
    pub fn tantivy_index(&self) -> &Index {
        &self.inner.index
    }

    /// Check a document against the schema without writing anything.
    ///
    /// Conversion is pure, so a caller that must touch another store first can
    /// reject an invalid document before it does.
    pub fn validate_doc(&self, doc: &Document) -> Result<()> {
        convert::doc_to_tantivy(&self.inner.fields, doc, None, None)?;
        Ok(())
    }

    /// Replace any document with this id.
    pub fn index_doc(&self, doc: &Document) -> Result<()> {
        self.write_doc(doc, true, None, None)
    }

    /// [`index_doc`](Self::index_doc) for a document the index is known not to
    /// hold, so no tombstone is written for the one it would have replaced.
    ///
    /// Tantivy keeps deletes in a queue belonging to the index, and every
    /// writer feeding it contends on that queue. Replacing a document that is
    /// not there costs a trip through it for nothing: on a bulk load of new
    /// documents across sixteen write streams, not writing the tombstone was
    /// worth 16% -- 78,874 docs/s against 67,646.
    ///
    /// Be wrong about "known not to hold" and the index keeps both copies, and
    /// no later write repairs it. The only safe caller is one that has just
    /// learned it from a store that decides the question, which is why this
    /// takes no `if_version`: there is no version to compare against a
    /// document that does not exist.
    pub fn index_doc_new(&self, doc: &Document) -> Result<()> {
        self.write_doc(doc, false, None, None)
    }

    /// [`index_doc`](Self::index_doc), recording what an evicted record would
    /// need to be rebuilt: the document store's version, and -- when the
    /// engine is configured to evict -- the verbatim body.
    ///
    /// The body is passed rather than derived because a document rebuilt from
    /// typed fields is not the document that was written: a field that may
    /// hold an array comes back as a one-element array when a scalar went in,
    /// and every field imported from an OpenSearch mapping may hold an array.
    /// Without the original bytes, `_source` would change shape depending on
    /// whether a document happened to still be cached.
    pub fn index_doc_versioned(
        &self,
        doc: &Document,
        version: u64,
        source: Option<&str>,
    ) -> Result<()> {
        self.write_doc(doc, true, Some(version), source)
    }

    /// [`index_doc_new`](Self::index_doc_new), recording the version and body.
    pub fn index_doc_new_versioned(
        &self,
        doc: &Document,
        version: u64,
        source: Option<&str>,
    ) -> Result<()> {
        self.write_doc(doc, false, Some(version), source)
    }

    fn write_doc(
        &self,
        doc: &Document,
        replaces_existing: bool,
        version: Option<u64>,
        source: Option<&str>,
    ) -> Result<()> {
        let td = convert::doc_to_tantivy(&self.inner.fields, doc, version, source)?;
        let writer = self.inner.writer.read();
        let writer = writer.as_ref().ok_or_else(closed)?;
        if replaces_existing {
            writer.delete_term(self.inner.fields.id_term(&doc.id));
        }
        writer.add_document(td).map_err(tv)?;
        self.inner
            .pending_shard(&doc.id)
            .lock()
            .insert(doc.id.clone(), Some(doc.clone()));
        self.inner.pending.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Apply update ops to a document the caller already has, touching
    /// nothing. The op semantics, without the read or the write.
    ///
    /// For a caller holding a better copy of the document than this index can
    /// rebuild: `wagon-api`'s `EngineSink` has the whole body in the document
    /// store, fields declared `stored: false` included, so it does the read
    /// and the write itself and takes only the semantics from here. Without
    /// this, that caller would have to reimplement seven operators that have
    /// one definition on purpose.
    pub fn apply_update_ops(&self, doc: &mut Document, ops: &[UpdateOp]) -> Result<()> {
        update::apply_ops(&self.inner.fields, doc, ops)
    }

    /// Read-modify-write a document. `upsert` supplies the document when absent.
    ///
    /// **Only `stored` fields survive**, because the read is of the index and
    /// the index keeps nothing else: a field declared `stored: false` is not
    /// in the document that comes back and is therefore not in the document
    /// that goes in. The whole document is reindexed either way; Wagon has no
    /// partial write into the inverted index.
    ///
    /// A caller that cannot accept that -- the server, which promises not to
    /// lose a field it was never told about -- holds the body elsewhere and
    /// uses [`apply_update_ops`](Self::apply_update_ops) instead. This entry
    /// point stays for an embedder with nothing but the index, where the
    /// lossy read is the only read there is.
    pub fn update_doc(
        &self,
        id: &DocId,
        ops: &[UpdateOp],
        upsert: Option<&Document>,
    ) -> Result<()> {
        let mut doc = match self.get_document(id)? {
            Some(doc) => doc,
            None => match upsert {
                Some(seed) => {
                    let mut seed = seed.clone();
                    seed.id.clone_from(id);
                    seed
                }
                None => return Err(WagonError::DocNotFound(id.clone())),
            },
        };
        update::apply_ops(&self.inner.fields, &mut doc, ops)?;
        self.index_doc(&doc)
    }

    pub fn delete_doc(&self, id: &DocId) -> Result<()> {
        let writer = self.inner.writer.read();
        let writer = writer.as_ref().ok_or_else(closed)?;
        writer.delete_term(self.inner.fields.id_term(id));
        self.inner.pending_shard(id).lock().insert(id.clone(), None);
        self.inner.pending.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Delete every document matching a compiled query. Used for retention.
    ///
    /// Unlike [`WagonIndex::delete_doc`], this cannot be reflected in the
    /// uncommitted-write cache: an update to a document deleted by a query
    /// earlier in the same commit window may still see the old document.
    pub fn delete_by_query(&self, query: Box<dyn tantivy::query::Query>) -> Result<()> {
        let writer = self.inner.writer.read();
        let writer = writer.as_ref().ok_or_else(closed)?;
        writer.delete_query(query).map_err(tv)?;
        self.inner.pending.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// The document as the writer currently sees it: uncommitted writes first,
    /// then the committed index. This is what `update_doc` reads.
    pub fn get_document(&self, id: &DocId) -> Result<Option<Document>> {
        if let Some(pending) = self.inner.pending_shard(id).lock().get(id) {
            return Ok(pending.clone());
        }
        self.reader().get_document(id)
    }

    /// Writes applied since the last commit. Zero means every write is visible to
    /// a fresh reader.
    pub fn pending_writes(&self) -> u64 {
        self.inner.pending.load(Ordering::Acquire)
    }

    /// Commits so far. Bumped once per successful commit; a reader carries the
    /// generation it was taken at.
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// Make every write so far visible to new readers.
    pub fn commit(&self) -> Result<()> {
        self.inner.commit()
    }

    /// Block until every write so far is visible, committing if needed.
    ///
    /// This is the read-your-writes path: a request that must see its own write
    /// calls this instead of waiting for the commit cadence. It is a real commit,
    /// so it costs what a commit costs; use it per request, not per document.
    pub fn wait_for_commit(&self) -> Result<()> {
        if self.pending_writes() == 0 {
            return Ok(());
        }
        self.commit()
    }

    /// Commit, and put a copy of the committed index in `dir`.
    ///
    /// Copying the directory as it is listed would not do. Merges go on in the
    /// background whoever else holds still, and each one replaces `meta.json`
    /// and deletes segments: a file could be gone between being listed and
    /// being copied, and, silently, `meta.json` could be copied after a merge
    /// whose new segment was not there yet when the directory was listed.
    pub fn persist(&self, dir: &Path) -> Result<()> {
        self.commit()?;
        std::fs::create_dir_all(dir)?;
        let index = &self.inner.index;
        // While these are held, the garbage collector leaves the segments they
        // name alone. The lock is what it takes to decide, so it cannot be
        // between reading the names and holding them.
        let metas = {
            let _lock = index
                .directory()
                .acquire_lock(&META_LOCK)
                .map_err(|e| WagonError::Storage(format!("locking the index: {e}")))?;
            index.load_metas().map_err(tv)?
        };
        let mut managed = vec![PathBuf::from("meta.json")];
        for segment in &metas.segments {
            for file in segment.list_files() {
                // Named whether or not the segment has any deletes.
                if segment.delete_opstamp().is_none()
                    && file.extension().is_some_and(|ext| ext == "del")
                {
                    continue;
                }
                link_or_copy(&self.inner.dir.join(&file), &dir.join(&file))?;
                managed.push(file);
            }
            let Some(graphs) = &self.inner.graphs else {
                continue;
            };
            for graph in graphs.files_of(&segment.id().uuid_string()) {
                match link_or_copy(&graph, &dir.join(graph.file_name().unwrap_or_default())) {
                    // Swept after a merge, and it only makes a search faster.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    other => other?,
                }
            }
        }
        // Tantivy deletes only what is listed here, so a file left out would
        // stay for as long as the restored index does.
        std::fs::write(dir.join(".managed.json"), serde_json::to_vec(&managed)?)?;
        std::fs::write(dir.join("meta.json"), serde_json::to_vec_pretty(&metas)?)?;
        Ok(())
    }

    /// Stop writing, and let go of the directory.
    ///
    /// Tantivy allows a directory one writer, and the writer goes on working
    /// after the last commit: merges run in the background, and create files.
    /// So a directory can be opened again, or removed, only once the writer
    /// is gone and its merges have finished. Dropping this index does the
    /// first and not the second, and only when the last search or scroll
    /// still holding it lets go. This does both, now.
    ///
    /// Readers already taken go on working. Uncommitted writes are lost.
    pub fn close(&self) -> Result<()> {
        let writer = self.inner.writer.write().take();
        match writer {
            Some(writer) => writer.wait_merging_threads().map_err(tv),
            None => Ok(()),
        }
    }

    /// Current reader. Cheap: clones an Arc.
    pub fn reader(&self) -> IndexReader {
        IndexReader {
            inner: self.inner.current.load_full(),
        }
    }

    pub fn num_docs(&self) -> u64 {
        self.inner.current.load().searcher.num_docs()
    }

    /// The HNSW graphs beside this index, or `None` when the schema declares
    /// no `dense_vector` field.
    pub fn vector_graphs(&self) -> Option<&Arc<VectorGraphs>> {
        self.inner.graphs.as_ref()
    }

    /// Build every graph the current segments are missing, here and now, and
    /// return how many were written.
    ///
    /// The background builder does this on its own, but "on its own" has no
    /// moment a caller can wait for. A test that wants to compare the graph
    /// against the scan has to know the graph exists; so does a tool that
    /// wants an index warm before it serves. Idempotent, so calling it when
    /// the builder has already been round costs a `stat` per segment.
    pub fn build_vector_graphs(&self) -> usize {
        self.inner.build_graphs()
    }
}

impl std::fmt::Debug for WagonIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WagonIndex")
            .field("index", &self.inner.schema.name)
            .field("num_docs", &self.num_docs())
            .field("pending_writes", &self.pending_writes())
            .field("generation", &self.generation())
            .finish()
    }
}

impl std::fmt::Debug for IndexReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexReader")
            .field("index", &self.inner.schema.name)
            .field("generation", &self.inner.generation)
            .field("num_docs", &self.num_docs())
            .finish()
    }
}

impl Drop for WagonIndex {
    fn drop(&mut self) {
        if let Some(mut committer) = self.committer.take() {
            {
                let (lock, cv) = &*committer.stop;
                *lock.lock() = true;
                cv.notify_all();
            }
            if let Some(handle) = committer.handle.take() {
                let _ = handle.join();
            }
        }
        if let Some(mut builder) = self.graph_builder.take() {
            self.inner
                .graph_stop
                .store(true, std::sync::atomic::Ordering::Release);
            // The flag alone is not enough: the thread may be parked on the
            // condvar, where it will not read anything until it is woken.
            // Both the lock and the notify, so a parked thread and a building
            // one each notice.
            drop(self.inner.graph_work.lock());
            self.inner.graph_wake.notify_all();
            if let Some(handle) = builder.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Inner {
    /// The uncommitted-writes map a document belongs to.
    ///
    /// FNV-1a, so the choice is the same in every process and every release.
    /// It never leaves memory, so it would survive a weaker hash, but a map
    /// whose shard can move is a map that loses a read-your-own-write.
    fn pending_shard(&self, id: &DocId) -> &PendingShard {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in id.as_str().as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        &self.pending_docs[(h % PENDING_SHARDS as u64) as usize]
    }

    fn commit(&self) -> Result<()> {
        // The exclusive side of the writer lock covers the counter reset too, so
        // a write racing with a commit is never counted as committed.
        let mut writer = self.writer.write();
        let writer = writer.as_mut().ok_or_else(closed)?;
        writer.commit().map_err(tv)?;
        self.pending.store(0, Ordering::Release);
        for shard in self.pending_docs.iter() {
            shard.lock().clear();
        }
        self.tantivy_reader.reload().map_err(tv)?;
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.current.store(Arc::new(ReaderInner {
            searcher: self.tantivy_reader.searcher(),
            fields: self.fields.clone(),
            schema: self.schema.clone(),
            tokenizers: self.tokenizers.clone(),
            generation,
            graphs: self.graphs.clone(),
        }));
        // The commit itself does not build anything. A graph over a segment
        // of any size takes seconds to minutes, and `wait_for_commit` is on
        // the request path -- read-your-writes must not wait for an index
        // structure that only makes later queries faster. Until the builder
        // catches up, `knn` on the new segment scans, which is exact.
        if self.graphs.is_some() {
            *self.graph_work.lock() = true;
            self.graph_wake.notify_all();
        }
        Ok(())
    }

    /// Build every missing graph for the current reader, and delete the files
    /// of segments that have gone. Runs on whichever thread calls it.
    fn build_graphs(&self) -> usize {
        let Some(graphs) = &self.graphs else {
            return 0;
        };
        let searcher = self.current.load().searcher.clone();
        let segments = searcher.segment_readers();
        // Sweep first: a merge replaces segments, and building graphs for the
        // new ones before dropping the old ones' would hold both in memory at
        // the peak, which is when there is least of it.
        graphs.sweep(segments);
        graphs.build_missing(segments, &self.fields, &|| {
            self.graph_stop.load(Ordering::Acquire)
        })
    }
}

fn spawn_committer(inner: &Arc<Inner>) -> Committer {
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let interval = Duration::from_millis(inner.schema.commit_interval_ms);
    let name = inner.schema.name.clone();
    let weak: Weak<Inner> = Arc::downgrade(inner);
    let stop_for_thread = stop.clone();

    let handle = std::thread::Builder::new()
        .name(format!("wagon-commit-{name}"))
        .spawn(move || loop {
            {
                let (lock, cv) = &*stop_for_thread;
                let mut stopped = lock.lock();
                if !*stopped {
                    cv.wait_for(&mut stopped, interval);
                }
                if *stopped {
                    break;
                }
            }
            // Weak, so the committer never keeps the index alive.
            let Some(inner) = weak.upgrade() else { break };
            if inner.pending.load(Ordering::Acquire) == 0 {
                continue;
            }
            if let Err(e) = inner.commit() {
                tracing::error!(index = %inner.schema.name, error = %e, "background commit failed");
            }
        })
        .expect("spawning the commit thread");

    Committer {
        stop,
        handle: Some(handle),
    }
}

/// Start the thread that builds graphs for sealed segments.
///
/// One thread, not a pool: a build is CPU-bound and single-threaded, and this
/// runs beside a server that wants its cores for requests. An index that is
/// behind on graphs answers `knn` by scanning, which is exact, so falling
/// behind costs latency and never correctness -- which is the whole reason
/// this is allowed to be slow and off to one side.
fn spawn_graph_builder(inner: &Arc<Inner>) -> GraphBuilder {
    let name = inner.schema.name.clone();
    let weak: Weak<Inner> = Arc::downgrade(inner);

    let handle = std::thread::Builder::new()
        .name(format!("wagon-hnsw-{name}"))
        .spawn(move || loop {
            // Weak, so the builder never keeps the index alive.
            let Some(inner) = weak.upgrade() else { break };
            if inner.graph_stop.load(Ordering::Acquire) {
                break;
            }
            let woken = {
                let mut work = inner.graph_work.lock();
                if !*work {
                    // A timeout as well as the notify: `Drop` sets the stop
                    // flag and then notifies, and the notify races with the
                    // park. The wait is long because a missed wake-up costs a
                    // graph that lands half a second late and nothing else.
                    inner
                        .graph_wake
                        .wait_for(&mut work, Duration::from_millis(500));
                }
                std::mem::replace(&mut *work, false)
            };
            if woken && !inner.graph_stop.load(Ordering::Acquire) {
                inner.build_graphs();
            }
        })
        .expect("spawning the HNSW graph thread");

    GraphBuilder {
        handle: Some(handle),
    }
}

impl IndexReader {
    /// The searcher this reader was taken with. Everything in a request reads
    /// through this one searcher.
    pub fn searcher(&self) -> &Searcher {
        &self.inner.searcher
    }

    /// The analyzers the index this reader came from was opened with.
    pub fn tokenizers(&self) -> &TokenizerManager {
        &self.inner.tokenizers
    }

    pub fn fields(&self) -> &Arc<FieldMap> {
        &self.inner.fields
    }

    pub fn schema(&self) -> &IndexSchema {
        &self.inner.schema
    }

    pub fn tantivy_schema(&self) -> &tantivy::schema::Schema {
        self.inner.fields.tantivy_schema()
    }

    /// The commit this view was taken at.
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    /// The HNSW graphs this view may read, or `None` when the index has no
    /// `dense_vector` field. Query compilation picks this up through
    /// `QueryCtx::from_reader`, which is why no caller has to pass it.
    pub fn vector_graphs(&self) -> Option<&Arc<VectorGraphs>> {
        self.inner.graphs.as_ref()
    }

    pub fn num_docs(&self) -> u64 {
        self.inner.searcher.num_docs()
    }

    pub fn segment_readers(&self) -> &[SegmentReader] {
        self.inner.searcher.segment_readers()
    }

    /// Open the fast fields of one segment. Called once per segment by the
    /// collector, then read per document.
    pub fn segment_fast_fields(&self, segment_ord: u32) -> Result<SegmentFastFields> {
        let reader = self
            .inner
            .searcher
            .segment_readers()
            .get(segment_ord as usize)
            .ok_or_else(|| WagonError::Internal(format!("no segment {segment_ord}")))?;
        SegmentFastFields::open(&self.inner.fields, reader)
    }

    /// Same, for a `SegmentReader` the caller already has.
    pub fn open_fast_fields(&self, reader: &SegmentReader) -> Result<SegmentFastFields> {
        SegmentFastFields::open(&self.inner.fields, reader)
    }

    /// The id of every document `query` matches, in no particular order.
    pub fn matching_ids(&self, query: &dyn tantivy::query::Query) -> Result<Vec<DocId>> {
        self.searcher()
            .search(query, &tantivy::collector::DocSetCollector)
            .map_err(tv)?
            .into_iter()
            .map(|address| Ok(self.document_at(address)?.id))
            .collect()
    }

    /// Address of the document with this id, as of this reader.
    pub fn doc_address(&self, id: &str) -> Result<Option<DocAddress>> {
        let query = TermQuery::new(self.inner.fields.id_term(id), IndexRecordOption::Basic);
        // Tantivy 0.26: `TopDocs` is a builder, not a collector; the ordering has
        // to be chosen explicitly.
        let top = self
            .inner
            .searcher
            .search(&query, &TopDocs::with_limit(1).order_by_score())
            .map_err(tv)?;
        Ok(top.first().map(|(_, address)| *address))
    }

    /// Rebuild a Wagon document from the stored fields of the document with this
    /// id. Fields that are not `stored` do not come back.
    pub fn get_document(&self, id: &str) -> Result<Option<Document>> {
        let Some(address) = self.doc_address(id)? else {
            return Ok(None);
        };
        let td: TantivyDocument = self.inner.searcher.doc(address).map_err(tv)?;
        Ok(Some(convert::tantivy_to_doc(&self.inner.fields, &td)?))
    }

    /// The document and the store version it was written with.
    ///
    /// This is what makes a resident id map evictable: everything the store
    /// held about a document can be read back from the index, so a record can
    /// be dropped from memory and rebuilt on demand -- including the version,
    /// without which a compare-and-set against an evicted document could only
    /// refuse or guess.
    ///
    /// `None` for the version means the document predates the hidden column,
    /// which a caller must treat as "unknown" rather than as version zero.
    pub fn get_document_versioned(&self, id: &str) -> Result<Option<(Document, Option<u64>)>> {
        Ok(self
            .get_document_rebuildable(id)?
            .map(|(doc, version, _)| (doc, version)))
    }

    /// The same, plus the verbatim JSON the document was written with, when
    /// the index carries it.
    ///
    /// A caller rebuilding an evicted document-store record wants this, not
    /// the reconstructed `Document`: a field that may hold an array comes
    /// back from typed storage as a one-element array when a scalar went in,
    /// so `_source` would otherwise change shape depending on whether the
    /// document happened to still be cached.
    pub fn get_document_rebuildable(&self, id: &str) -> Result<Option<Rebuildable>> {
        let Some(address) = self.doc_address(id)? else {
            return Ok(None);
        };
        self.rebuildable_at(address).map(Some)
    }

    /// Same, by address.
    pub fn rebuildable_at(&self, address: DocAddress) -> Result<Rebuildable> {
        let td: TantivyDocument = self.inner.searcher.doc(address).map_err(tv)?;
        let version = convert::version_of(&self.inner.fields, &td);
        let source = convert::source_of(&self.inner.fields, &td);
        Ok((
            convert::tantivy_to_doc(&self.inner.fields, &td)?,
            version,
            source,
        ))
    }

    /// The address of every live document.
    pub fn addresses(&self) -> impl Iterator<Item = DocAddress> + '_ {
        self.segment_readers()
            .iter()
            .enumerate()
            .flat_map(|(ord, segment)| {
                segment
                    .doc_ids_alive()
                    .map(move |doc| DocAddress::new(ord as u32, doc))
            })
    }

    /// Same, by address: the collector path, which already has one.
    pub fn document_at(&self, address: DocAddress) -> Result<Document> {
        let td: TantivyDocument = self.inner.searcher.doc(address).map_err(tv)?;
        convert::tantivy_to_doc(&self.inner.fields, &td)
    }
}

/// What a write to an index that has been closed is told.
fn closed() -> WagonError {
    WagonError::Internal("this index has been closed".into())
}

/// A segment's files are written once, so a link is as good as a copy, and a
/// snapshot then costs only what changed since the last one.
fn link_or_copy(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::hard_link(from, to).is_err() {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

fn tv(e: tantivy::TantivyError) -> WagonError {
    WagonError::Storage(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wagon_core::schema::{FieldDef, FieldType};

    /// The precondition for making the resident id map evictable.
    ///
    /// That map costs 130 bytes a document that nothing evicts -- measured
    /// with every body already spilled to disk -- which is 12 GB at a hundred
    /// million documents and 121 GB at a billion. Dropping a record is only
    /// safe if everything the store held about it can be rebuilt from the
    /// index, **version included**: without the version a compare-and-set
    /// against an evicted document could only refuse or guess.
    mod evictable {
        use super::*;

        fn schema() -> IndexSchema {
            IndexSchema {
                name: "t".into(),
                id_field: "id".into(),
                fields: vec![
                    FieldDef {
                        name: "id".into(),
                        ftype: FieldType::Keyword { lowercase: false },
                        stored: true,
                        indexed: true,
                        fast: true,
                        multi: false,
                    },
                    FieldDef {
                        name: "n".into(),
                        ftype: FieldType::I64,
                        stored: true,
                        indexed: true,
                        fast: true,
                        multi: false,
                    },
                ],
                counters: Vec::new(),
                analyzers: Vec::new(),
                streaming: None,
                commit_interval_ms: 10,
                shards: 1,
                routing_field: None,
                shard_nodes: None,
                placement_version: 0,
            }
        }

        fn doc(id: &str, n: i64) -> Document {
            let mut d = Document::new(id);
            d.fields.insert("n".into(), wagon_core::Value::I64(n));
            d
        }

        #[test]
        fn the_version_comes_back_with_the_document() {
            let dir = tempfile::tempdir().expect("tempdir");
            let index = WagonIndex::open(dir.path(), schema()).expect("open");

            index
                .index_doc_new_versioned(&doc("a", 1), 1, None)
                .expect("write");
            index
                .index_doc_versioned(&doc("a", 2), 2, None)
                .expect("write");
            index
                .index_doc_versioned(&doc("a", 3), 3, None)
                .expect("write");
            index
                .index_doc_new_versioned(&doc("b", 9), 1, None)
                .expect("write");
            index.commit().expect("commit");

            let reader = index.reader();
            let (d, version) = reader
                .get_document_versioned("a")
                .expect("read")
                .expect("document a");
            assert_eq!(
                d.fields.get("n"),
                Some(&wagon_core::Value::I64(3)),
                "the latest body"
            );
            assert_eq!(version, Some(3), "and the version it was written with");

            let (_, version) = reader
                .get_document_versioned("b")
                .expect("read")
                .expect("document b");
            assert_eq!(version, Some(1));
        }

        #[test]
        fn a_document_written_without_a_version_reports_none_not_zero() {
            // "Unknown" and "version zero" are different answers, and a
            // compare-and-set that confused them would compare against a
            // version no document ever had.
            let dir = tempfile::tempdir().expect("tempdir");
            let index = WagonIndex::open(dir.path(), schema()).expect("open");
            index.index_doc(&doc("a", 1)).expect("write");
            index.commit().expect("commit");

            let (_, version) = index
                .reader()
                .get_document_versioned("a")
                .expect("read")
                .expect("document");
            assert_eq!(version, None, "absent, not zero");
        }

        #[test]
        fn the_hidden_column_does_not_reach_the_document() {
            let dir = tempfile::tempdir().expect("tempdir");
            let index = WagonIndex::open(dir.path(), schema()).expect("open");
            index
                .index_doc_new_versioned(&doc("a", 1), 7, None)
                .expect("write");
            index.commit().expect("commit");

            let (d, _) = index
                .reader()
                .get_document_versioned("a")
                .expect("read")
                .expect("document");
            assert!(
                !d.fields.keys().any(|k| k.starts_with("_kaus")),
                "internal column leaked into the document: {:?}",
                d.fields.keys().collect::<Vec<_>>()
            );
        }
    }
    use tempfile::TempDir;
    use wagon_core::Value;

    fn text(name: &str, sayt: bool) -> FieldDef {
        FieldDef {
            name: name.into(),
            ftype: FieldType::Text {
                analyzer: "standard".into(),
                search_as_you_type: sayt,
                positions: true,
            },
            stored: true,
            indexed: true,
            fast: false,
            multi: false,
        }
    }

    fn keyword(name: &str, lowercase: bool) -> FieldDef {
        FieldDef {
            name: name.into(),
            ftype: FieldType::Keyword { lowercase },
            stored: true,
            indexed: true,
            fast: true,
            multi: false,
        }
    }

    fn numeric(name: &str, ftype: FieldType, multi: bool) -> FieldDef {
        FieldDef {
            name: name.into(),
            ftype,
            stored: true,
            indexed: true,
            fast: true,
            multi,
        }
    }

    fn test_schema() -> IndexSchema {
        IndexSchema {
            streaming: None,
            analyzers: Vec::new(),
            name: "t".into(),
            id_field: "id".into(),
            fields: vec![
                keyword("id", false),
                text("title", true),
                keyword("status", true),
                numeric("likes", FieldType::I64, false),
                numeric("score", FieldType::F64, false),
                numeric("views", FieldType::U64, false),
                numeric("created", FieldType::Date, false),
                numeric("active", FieldType::Bool, false),
                numeric("tags", FieldType::I64, true),
                FieldDef {
                    name: "labels".into(),
                    ftype: FieldType::Keyword { lowercase: false },
                    stored: true,
                    indexed: true,
                    fast: false,
                    multi: true,
                },
            ],
            counters: vec![],
            commit_interval_ms: 1000,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        }
    }

    fn open(dir: &TempDir) -> WagonIndex {
        // Commits are driven by hand in the tests, so results do not depend on
        // the cadence thread winning a race.
        WagonIndex::open_with(
            dir.path(),
            test_schema(),
            IndexOptions {
                background_commit: false,
                ..IndexOptions::default()
            },
        )
        .expect("open")
    }

    fn doc(id: &str) -> Document {
        Document::new(id)
            .with("title", Value::Str("hello indic world".into()))
            .with("status", Value::Str("Published".into()))
            .with("likes", Value::I64(3))
            .with("score", Value::F64(1.5))
            .with("views", Value::U64(10))
            .with("created", Value::Date(1_700_000_000_123))
            .with("active", Value::Bool(true))
            .with("tags", Value::Arr(vec![Value::I64(1), Value::I64(2)]))
    }

    fn term_search(reader: &IndexReader, field: &str, text: &str) -> usize {
        let field = reader.fields().field(field).expect("field");
        let query = TermQuery::new(
            tantivy::Term::from_field_text(field, text),
            IndexRecordOption::Basic,
        );
        reader
            .searcher()
            .search(&query, &tantivy::collector::Count)
            .expect("search")
    }

    #[test]
    fn index_commit_search_and_fetch() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        index.index_doc(&doc("b")).unwrap();
        assert_eq!(index.pending_writes(), 2);
        // Nothing is visible before the commit.
        assert_eq!(index.num_docs(), 0);

        index.commit().unwrap();
        assert_eq!(index.pending_writes(), 0);
        assert_eq!(index.num_docs(), 2);

        let reader = index.reader();
        assert_eq!(term_search(&reader, "title", "indic"), 2);
        assert_eq!(term_search(&reader, "status", "Published"), 2);
        // Keyword terms are verbatim; the folded form lives in the subfield.
        assert_eq!(term_search(&reader, "status", "published"), 0);
        let lower = reader
            .fields()
            .subfield("status", SubField::Lower)
            .expect("lower");
        let query = TermQuery::new(
            tantivy::Term::from_field_text(lower, "published"),
            IndexRecordOption::Basic,
        );
        assert_eq!(
            reader
                .searcher()
                .search(&query, &tantivy::collector::Count)
                .unwrap(),
            2
        );

        let fetched = reader.get_document("a").unwrap().expect("doc a");
        assert_eq!(fetched.id, "a");
        assert_eq!(fetched.get("title"), Value::Str("hello indic world".into()));
        assert_eq!(fetched.get("likes"), Value::I64(3));
        assert_eq!(fetched.get("score"), Value::F64(1.5));
        assert_eq!(fetched.get("views"), Value::U64(10));
        assert_eq!(fetched.get("created"), Value::Date(1_700_000_000_123));
        assert_eq!(fetched.get("active"), Value::Bool(true));
        assert_eq!(
            fetched.get("tags"),
            Value::Arr(vec![Value::I64(1), Value::I64(2)])
        );
        assert!(reader.get_document("nope").unwrap().is_none());
    }

    #[test]
    fn upsert_replaces_rather_than_duplicating() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        index.commit().unwrap();
        index
            .index_doc(&doc("a").with("likes", Value::I64(9)))
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.num_docs(), 1);
        assert_eq!(
            index
                .reader()
                .get_document("a")
                .unwrap()
                .unwrap()
                .get("likes"),
            Value::I64(9)
        );
    }

    #[test]
    fn fast_fields_read_back_per_document() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        index.commit().unwrap();

        let reader = index.reader();
        let likes = reader.fields().fast_slot("likes").expect("likes is fast");
        let id_slot = reader.fields().fast_slot("id").expect("id is always fast");
        let address = reader.doc_address("a").unwrap().unwrap();
        let fast = reader.segment_fast_fields(address.segment_ord).unwrap();
        assert_eq!(fast.f64(likes, address.doc_id), Some(3.0));
        assert_eq!(fast.i64(likes, address.doc_id), Some(3));
        let mut buf = String::new();
        assert!(fast.str_into(id_slot, address.doc_id, &mut buf));
        assert_eq!(buf, "a");
        assert_eq!(fast.value(likes, address.doc_id), Value::I64(3));
        // A non-fast field has no slot at all.
        assert!(reader.fields().fast_slot("title").is_none());
    }

    #[test]
    fn update_ops_each_variant() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        index.commit().unwrap();
        let id = "a".to_string();

        let get = |index: &WagonIndex| index.get_document(&id).unwrap().unwrap();

        // Set
        index
            .update_doc(
                &id,
                &[UpdateOp::Set {
                    field: "likes".into(),
                    value: Value::I64(7),
                }],
                None,
            )
            .unwrap();
        assert_eq!(get(&index).get("likes"), Value::I64(7));

        // SetIfAbsent: present, so no change.
        index
            .update_doc(
                &id,
                &[UpdateOp::SetIfAbsent {
                    field: "likes".into(),
                    value: Value::I64(100),
                }],
                None,
            )
            .unwrap();
        assert_eq!(get(&index).get("likes"), Value::I64(7));

        // Unset, then SetIfAbsent takes effect.
        index
            .update_doc(
                &id,
                &[UpdateOp::Unset {
                    field: "likes".into(),
                }],
                None,
            )
            .unwrap();
        assert_eq!(get(&index).get("likes"), Value::Null);
        index
            .update_doc(
                &id,
                &[UpdateOp::SetIfAbsent {
                    field: "likes".into(),
                    value: Value::I64(100),
                }],
                None,
            )
            .unwrap();
        assert_eq!(get(&index).get("likes"), Value::I64(100));

        // Incr keeps the declared type.
        index
            .update_doc(
                &id,
                &[UpdateOp::Incr {
                    field: "likes".into(),
                    by: 5.0,
                }],
                None,
            )
            .unwrap();
        assert_eq!(get(&index).get("likes"), Value::I64(105));
        index
            .update_doc(
                &id,
                &[UpdateOp::Incr {
                    field: "score".into(),
                    by: 0.25,
                }],
                None,
            )
            .unwrap();
        assert_eq!(get(&index).get("score"), Value::F64(1.75));
        // Incr on an absent field starts from zero.
        index
            .update_doc(
                &id,
                &[UpdateOp::Unset {
                    field: "views".into(),
                }],
                None,
            )
            .unwrap();
        index
            .update_doc(
                &id,
                &[UpdateOp::Incr {
                    field: "views".into(),
                    by: 2.0,
                }],
                None,
            )
            .unwrap();
        assert_eq!(get(&index).get("views"), Value::U64(2));

        // AppendUnique skips values already present.
        index
            .update_doc(
                &id,
                &[UpdateOp::AppendUnique {
                    field: "tags".into(),
                    values: vec![Value::I64(2), Value::I64(3)],
                }],
                None,
            )
            .unwrap();
        assert_eq!(
            get(&index).get("tags"),
            Value::Arr(vec![Value::I64(1), Value::I64(2), Value::I64(3)])
        );

        // RemoveValues
        index
            .update_doc(
                &id,
                &[UpdateOp::RemoveValues {
                    field: "tags".into(),
                    values: vec![Value::I64(1)],
                }],
                None,
            )
            .unwrap();
        assert_eq!(
            get(&index).get("tags"),
            Value::Arr(vec![Value::I64(2), Value::I64(3)])
        );

        // Trim drops the oldest first.
        index
            .update_doc(
                &id,
                &[UpdateOp::AppendUnique {
                    field: "tags".into(),
                    values: vec![Value::I64(4), Value::I64(5)],
                }],
                None,
            )
            .unwrap();
        index
            .update_doc(
                &id,
                &[UpdateOp::Trim {
                    field: "tags".into(),
                    max: 2,
                }],
                None,
            )
            .unwrap();
        assert_eq!(
            get(&index).get("tags"),
            Value::Arr(vec![Value::I64(4), Value::I64(5)])
        );

        // Everything survives a commit, including the array shape.
        index.commit().unwrap();
        let committed = index.reader().get_document(&id).unwrap().unwrap();
        assert_eq!(
            committed.get("tags"),
            Value::Arr(vec![Value::I64(4), Value::I64(5)])
        );
        assert_eq!(committed.get("likes"), Value::I64(105));
    }

    #[test]
    fn update_rejects_bad_input() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        let id = "a".to_string();

        // A string into a numeric field.
        let err = index
            .update_doc(
                &id,
                &[UpdateOp::Set {
                    field: "likes".into(),
                    value: Value::Str("x".into()),
                }],
                None,
            )
            .unwrap_err();
        assert_eq!(err.status_code(), 400);

        // Incr on text.
        let err = index
            .update_doc(
                &id,
                &[UpdateOp::Incr {
                    field: "title".into(),
                    by: 1.0,
                }],
                None,
            )
            .unwrap_err();
        assert_eq!(err.status_code(), 400);

        // Unknown field: no dynamic mapping.
        let err = index
            .update_doc(
                &id,
                &[UpdateOp::Set {
                    field: "nope".into(),
                    value: Value::I64(1),
                }],
                None,
            )
            .unwrap_err();
        assert_eq!(err.status_code(), 400);

        // An array into a single-valued field.
        let err = index
            .update_doc(
                &id,
                &[UpdateOp::Set {
                    field: "likes".into(),
                    value: Value::Arr(vec![Value::I64(1), Value::I64(2)]),
                }],
                None,
            )
            .unwrap_err();
        assert_eq!(err.status_code(), 400);
    }

    #[test]
    fn upsert_path() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        let missing = "ghost".to_string();
        let ops = [UpdateOp::Incr {
            field: "likes".into(),
            by: 1.0,
        }];

        // Without an upsert the document must not be created.
        let err = index.update_doc(&missing, &ops, None).unwrap_err();
        assert!(matches!(err, WagonError::DocNotFound(ref id) if id == "ghost"));
        assert_eq!(err.status_code(), 404);
        index.commit().unwrap();
        assert_eq!(index.num_docs(), 0);

        // With one, it is created from the seed and the ops are applied on top.
        let seed = Document::new("ignored").with("title", Value::Str("seeded".into()));
        index.update_doc(&missing, &ops, Some(&seed)).unwrap();
        index.commit().unwrap();
        let created = index
            .reader()
            .get_document(&missing)
            .unwrap()
            .expect("created");
        assert_eq!(created.id, "ghost");
        assert_eq!(created.get("title"), Value::Str("seeded".into()));
        assert_eq!(created.get("likes"), Value::I64(1));

        // A second update now finds it and does not need the seed.
        index.update_doc(&missing, &ops, None).unwrap();
        index.commit().unwrap();
        assert_eq!(
            index
                .reader()
                .get_document(&missing)
                .unwrap()
                .unwrap()
                .get("likes"),
            Value::I64(2)
        );
    }

    #[test]
    fn update_sees_its_own_uncommitted_write() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        // No commit: the searcher cannot see it, but the writer must.
        index
            .update_doc(
                &"a".to_string(),
                &[UpdateOp::Incr {
                    field: "likes".into(),
                    by: 1.0,
                }],
                None,
            )
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.num_docs(), 1);
        assert_eq!(
            index
                .reader()
                .get_document("a")
                .unwrap()
                .unwrap()
                .get("likes"),
            Value::I64(4)
        );
    }

    #[test]
    fn delete_then_gone_after_commit() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        index.index_doc(&doc("b")).unwrap();
        index.commit().unwrap();
        assert_eq!(index.num_docs(), 2);

        index.delete_doc(&"a".to_string()).unwrap();
        // Still there until the commit.
        assert_eq!(index.num_docs(), 2);
        index.commit().unwrap();
        assert_eq!(index.num_docs(), 1);
        let reader = index.reader();
        assert!(reader.get_document("a").unwrap().is_none());
        assert!(reader.get_document("b").unwrap().is_some());
        // A deleted document is not resurrected by a read-modify-write.
        let err = index
            .update_doc(
                &"a".to_string(),
                &[UpdateOp::Incr {
                    field: "likes".into(),
                    by: 1.0,
                }],
                None,
            )
            .unwrap_err();
        assert!(matches!(err, WagonError::DocNotFound(_)));
    }

    #[test]
    fn delete_by_query_removes_matches() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        index
            .index_doc(&doc("b").with("status", Value::Str("Draft".into())))
            .unwrap();
        index.commit().unwrap();

        let status = index.fields().field("status").unwrap();
        let query = TermQuery::new(
            tantivy::Term::from_field_text(status, "Draft"),
            IndexRecordOption::Basic,
        );
        index.delete_by_query(Box::new(query)).unwrap();
        index.commit().unwrap();
        assert_eq!(index.num_docs(), 1);
        assert!(index.reader().get_document("a").unwrap().is_some());
    }

    #[test]
    fn reader_is_isolated_from_later_writes() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        index.commit().unwrap();

        let old = index.reader();
        assert_eq!(old.num_docs(), 1);
        let generation = old.generation();

        index.index_doc(&doc("b")).unwrap();
        index.commit().unwrap();

        // The reader taken earlier keeps its view.
        assert_eq!(old.num_docs(), 1);
        assert!(old.get_document("b").unwrap().is_none());
        assert_eq!(old.generation(), generation);
        // Cloning is an Arc bump and sees the same thing.
        assert_eq!(old.clone().num_docs(), 1);

        // A fresh reader sees both.
        let fresh = index.reader();
        assert_eq!(fresh.num_docs(), 2);
        assert!(fresh.get_document("b").unwrap().is_some());
        assert_eq!(fresh.generation(), generation + 1);
    }

    #[test]
    fn wait_for_commit_gives_read_your_writes() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index.index_doc(&doc("a")).unwrap();
        assert_eq!(index.reader().num_docs(), 0);
        index.wait_for_commit().unwrap();
        assert_eq!(index.reader().num_docs(), 1);
        assert_eq!(index.pending_writes(), 0);
        // A second call with nothing pending is a no-op.
        let generation = index.generation();
        index.wait_for_commit().unwrap();
        assert_eq!(index.generation(), generation);
    }

    #[test]
    fn background_committer_commits_and_stops() {
        let dir = TempDir::new().unwrap();
        let mut schema = test_schema();
        schema.commit_interval_ms = 50;
        let index = WagonIndex::open_with(dir.path(), schema, IndexOptions::default()).unwrap();
        index.index_doc(&doc("a")).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while index.num_docs() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            index.num_docs(),
            1,
            "the background committer should have committed"
        );
        assert_eq!(index.pending_writes(), 0);
        // Dropping stops the thread; if it did not join, this test would hang.
        drop(index);
    }

    #[test]
    fn search_as_you_type_builds_three_subfields() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        let fields = index.fields();
        let [n2, n3, np] = wagon_schema::sayt_subfields("title");
        assert_eq!(n2, "title._2gram");
        assert_eq!(n3, "title._3gram");
        assert_eq!(np, "title._prefix");

        let tantivy_schema = fields.tantivy_schema();
        for name in [&n2, &n3, &np] {
            let field = tantivy_schema
                .get_field(name)
                .expect("subfield in the tantivy schema");
            let entry = tantivy_schema.get_field_entry(field);
            assert!(entry.is_indexed(), "{name} must be indexed");
            assert!(!entry.is_stored(), "{name} must not be stored");
        }
        assert_eq!(
            fields.subfield("title", SubField::Gram2),
            tantivy_schema.get_field(&n2).ok()
        );
        assert_eq!(
            fields.subfield("title", SubField::Gram3),
            tantivy_schema.get_field(&n3).ok()
        );
        assert_eq!(
            fields.subfield("title", SubField::Prefix),
            tantivy_schema.get_field(&np).ok()
        );
        assert_eq!(
            fields.resolve("title._prefix"),
            tantivy_schema.get_field(&np).ok()
        );
        assert_eq!(fields.resolve("title._lower"), None);
        assert!(fields.get("title").unwrap().is_sayt());

        // A field without search_as_you_type gets none of them.
        assert_eq!(fields.subfield("status", SubField::Gram2), None);
        // A lowercase keyword gets its folded subfield instead.
        assert!(fields.subfield("status", SubField::Lower).is_some());
        assert!(fields.resolve("status._lower").is_some());

        // The subfields are populated, not merely declared.
        index.index_doc(&doc("a")).unwrap();
        index.commit().unwrap();
        let reader = index.reader();
        let prefix = fields.subfield("title", SubField::Prefix).unwrap();
        let query = TermQuery::new(
            tantivy::Term::from_field_text(prefix, "hel"),
            IndexRecordOption::Basic,
        );
        assert_eq!(
            reader
                .searcher()
                .search(&query, &tantivy::collector::Count)
                .unwrap(),
            1
        );

        // And each shingle subfield holds what its own analyzer produces, so a
        // query built with the same analyzer finds it.
        for (sub, analyzer) in [
            (SubField::Gram2, wagon_analysis::SHINGLE_2),
            (SubField::Gram3, wagon_analysis::SHINGLE_3),
        ] {
            let field = fields.subfield("title", sub).unwrap();
            let tokens = wagon_analysis::analyze(analyzer, "hello indic world").unwrap();
            let token = tokens.first().expect("the analyzer emits a shingle");
            let query = TermQuery::new(
                tantivy::Term::from_field_text(field, &token.text),
                IndexRecordOption::Basic,
            );
            assert_eq!(
                reader
                    .searcher()
                    .search(&query, &tantivy::collector::Count)
                    .unwrap(),
                1,
                "{analyzer} subfield should match {:?}",
                token.text
            );
        }
    }

    #[test]
    fn id_field_is_always_stored_and_fast() {
        let dir = TempDir::new().unwrap();
        let mut schema = test_schema();
        // Declared stored=false, fast=false: the translation must override both.
        schema.fields[0] = FieldDef {
            name: "id".into(),
            ftype: FieldType::Keyword { lowercase: false },
            stored: false,
            indexed: false,
            fast: false,
            multi: false,
        };
        let index = WagonIndex::open_with(
            dir.path(),
            schema,
            IndexOptions {
                background_commit: false,
                ..IndexOptions::default()
            },
        )
        .unwrap();
        let fields = index.fields();
        let entry = fields.tantivy_schema().get_field_entry(fields.id_field());
        assert!(entry.is_stored());
        assert!(entry.is_indexed());
        assert_eq!(fields.fast_slot("id"), Some(0));

        index.index_doc(&doc("a")).unwrap();
        index.commit().unwrap();
        assert!(index.reader().get_document("a").unwrap().is_some());
    }

    #[test]
    fn id_field_must_be_a_keyword() {
        let mut schema = test_schema();
        schema.fields[0] = FieldDef {
            name: "id".into(),
            ftype: FieldType::I64,
            ..schema.fields[0].clone()
        };
        let dir = TempDir::new().unwrap();
        let err = WagonIndex::open_with(dir.path(), schema, IndexOptions::default()).unwrap_err();
        assert!(matches!(err, WagonError::Schema(_)));
    }

    #[test]
    fn reopening_an_index_keeps_its_documents() {
        let dir = TempDir::new().unwrap();
        {
            let index = open(&dir);
            index.index_doc(&doc("a")).unwrap();
            index.commit().unwrap();
        }
        let index = open(&dir);
        assert_eq!(index.num_docs(), 1);
        assert!(index.reader().get_document("a").unwrap().is_some());
    }

    #[test]
    fn empty_strings_are_skipped_not_indexed_as_an_empty_term() {
        let dir = TempDir::new().unwrap();
        let index = open(&dir);
        index
            .index_doc(&doc("a").with("status", Value::Str(String::new())))
            .unwrap();
        index.commit().unwrap();

        let reader = index.reader();
        // The `keyword` analyzer emits a token even for empty input, so an empty
        // value must never reach it.
        assert_eq!(term_search(&reader, "status", ""), 0);
        // The field is absent from the document, not present and empty.
        assert_eq!(
            reader.get_document("a").unwrap().unwrap().get("status"),
            Value::Null
        );
        // Everything else about the document is intact.
        assert_eq!(index.num_docs(), 1);
        assert_eq!(term_search(&reader, "title", "indic"), 1);
    }

    /// Making a document *visible* and making it *durable* are two jobs, and
    /// Tantivy does both on every commit. These are about doing only the
    /// first, and about the marker that makes the second one's absence safe.
    ///
    /// See `crates/wagon-index/src/durability.rs` for the argument.
    mod visible_without_durable {
        use super::*;

        /// The skipped-fsync counter is process-global, so every test here
        /// takes this before touching an on-demand directory: one that only
        /// the counting test took would still read the others' work.
        static SERIALISE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

        fn open_with_durability(dir: &TempDir, durability: Durability) -> WagonIndex {
            WagonIndex::open_with(
                dir.path(),
                test_schema(),
                IndexOptions {
                    background_commit: false,
                    durability,
                    ..IndexOptions::default()
                },
            )
            .expect("open")
        }

        #[test]
        fn an_on_demand_commit_is_still_a_commit() {
            let _guard = SERIALISE.lock();
            // Visibility is the half that must not change: a document is
            // findable after a commit, and not before it, exactly as before.
            let dir = TempDir::new().unwrap();
            let index = open_with_durability(&dir, Durability::OnDemand);
            index.index_doc(&doc("a")).unwrap();
            assert_eq!(index.num_docs(), 0, "visible before the commit");
            index.commit().unwrap();
            assert_eq!(index.num_docs(), 1);
            assert_eq!(term_search(&index.reader(), "title", "indic"), 1);
            assert!(index.reader().get_document("a").unwrap().is_some());
        }

        #[test]
        fn on_demand_skips_the_flushes_a_commit_would_have_issued() {
            // A marker file proves the wrapper was installed. It does not
            // prove the wrapper is on the path a commit takes, which is the
            // only reason any of this is worth doing -- so count.
            let _guard = SERIALISE.lock();

            let dir = TempDir::new().unwrap();
            let before = durability::syncs_skipped();
            let index = open_with_durability(&dir, Durability::EveryCommit);
            index.index_doc(&doc("a")).unwrap();
            index.commit().unwrap();
            drop(index);
            assert_eq!(
                durability::syncs_skipped(),
                before,
                "the default policy must reach Tantivy's own fsyncs"
            );

            let dir = TempDir::new().unwrap();
            let before = durability::syncs_skipped();
            let index = open_with_durability(&dir, Durability::OnDemand);
            index.index_doc(&doc("a")).unwrap();
            index.commit().unwrap();
            drop(index);
            assert!(
                durability::syncs_skipped() > before,
                "an on-demand commit issued every flush a durable one would have"
            );
        }

        #[test]
        fn the_marker_says_which_policy_wrote_the_directory() {
            let _guard = SERIALISE.lock();
            let every = TempDir::new().unwrap();
            let on_demand = TempDir::new().unwrap();
            let a = open_with_durability(&every, Durability::EveryCommit);
            let b = open_with_durability(&on_demand, Durability::OnDemand);
            a.index_doc(&doc("a")).unwrap();
            b.index_doc(&doc("a")).unwrap();
            a.commit().unwrap();
            b.commit().unwrap();

            assert!(
                !unsynced_marker(every.path()).exists(),
                "a durably committed directory must not be condemned"
            );
            assert!(
                unsynced_marker(on_demand.path()).exists(),
                "an unsynced directory with nothing on disk saying so is the \
                 whole hazard"
            );
            // And the marker is beside the directory, so a snapshot of the
            // directory cannot carry it.
            assert!(!on_demand.path().join("index.unsynced").exists());
        }

        #[test]
        fn opening_condemns_the_directory_without_waiting_for_a_commit() {
            let _guard = SERIALISE.lock();
            // Tantivy writes `meta.json` when it creates an index, before
            // anybody has committed anything, so a marker written on the
            // first commit would arrive after the first unsynced write.
            //
            // The *ordering inside* `open_directory` -- marker fsynced before
            // Tantivy touches the directory -- is argued in `durability.rs`
            // and is not what this checks: no test on one machine can observe
            // it, because observing it needs the power to go between the two.
            let dir = TempDir::new().unwrap();
            let marker = unsynced_marker(dir.path());
            assert!(!marker.exists());
            let _index = open_with_durability(&dir, Durability::OnDemand);
            assert!(
                marker.exists(),
                "an index that has not committed yet has still written meta.json"
            );
        }

        /// What a power cut leaves behind, as close as a test on one machine
        /// can get: the commit happened, `meta.json` is on disk naming the
        /// segments, and the segment bytes never reached the platter.
        ///
        /// Tantivy cannot read that directory, and no amount of care inside
        /// Tantivy could -- the information needed to repair it is not there.
        /// The only correct answer is to not believe it, which is what the
        /// marker buys.
        #[test]
        fn a_directory_torn_by_a_power_cut_is_discarded_rather_than_opened() {
            let _guard = SERIALISE.lock();
            let dir = TempDir::new().unwrap();
            {
                let index = open_with_durability(&dir, Durability::OnDemand);
                index.index_doc(&doc("a")).unwrap();
                index.index_doc(&doc("b")).unwrap();
                index.commit().unwrap();
                assert_eq!(index.num_docs(), 2);
            }

            // Zero every segment file, leaving meta.json intact: the shape a
            // delayed-allocation filesystem leaves after losing power.
            let mut torn = 0;
            for entry in std::fs::read_dir(dir.path()).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if name == "meta.json" || name.starts_with('.') || path.is_dir() {
                    continue;
                }
                std::fs::write(&path, b"").unwrap();
                torn += 1;
            }
            assert!(torn > 0, "the commit wrote no segment files to tear");

            assert!(
                discard_if_unsynced(dir.path()).unwrap(),
                "the torn directory was accepted"
            );
            assert!(!dir.path().exists(), "it was accepted in part");

            // And what comes back is an empty index that opens, which is what
            // a replay of the log then fills.
            let index = open_with_durability(&dir, Durability::OnDemand);
            assert_eq!(index.num_docs(), 0);
        }

        #[test]
        fn a_durably_committed_directory_survives_the_same_boot_check() {
            let _guard = SERIALISE.lock();
            // The other half, and the one that would make the mechanism
            // useless if it were wrong: a directory nobody condemned keeps
            // its documents.
            let dir = TempDir::new().unwrap();
            {
                let index = open_with_durability(&dir, Durability::EveryCommit);
                index.index_doc(&doc("a")).unwrap();
                index.commit().unwrap();
            }
            assert!(!discard_if_unsynced(dir.path()).unwrap());
            let index = open_with_durability(&dir, Durability::EveryCommit);
            assert_eq!(index.num_docs(), 1);
        }
    }

    #[test]
    fn json_fields_are_stored_only() {
        let dir = TempDir::new().unwrap();
        let mut schema = test_schema();
        schema.fields.push(FieldDef {
            name: "meta".into(),
            ftype: FieldType::Json,
            stored: true,
            indexed: true,
            fast: true,
            multi: false,
        });
        let index = WagonIndex::open_with(
            dir.path(),
            schema,
            IndexOptions {
                background_commit: false,
                ..IndexOptions::default()
            },
        )
        .unwrap();
        let mapped = index.fields().get("meta").unwrap();
        assert!(
            !mapped.def.indexed,
            "json is stored only, whatever was declared"
        );
        assert!(!mapped.def.fast);
        assert!(mapped.fast_slot.is_none());

        let mut obj = std::collections::BTreeMap::new();
        obj.insert("k".to_string(), Value::Str("v".into()));
        index
            .index_doc(&doc("a").with("meta", Value::Obj(obj.clone())))
            .unwrap();
        index.commit().unwrap();
        assert_eq!(
            index
                .reader()
                .get_document("a")
                .unwrap()
                .unwrap()
                .get("meta"),
            Value::Obj(obj)
        );
    }
}
