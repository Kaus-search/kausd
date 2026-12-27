//! `MemEngine`: the reference [`Engine`](crate::Engine) implementation.
//!
//! It holds the same three stores the real engine does — an index (here a plain
//! map of documents), a counter store and a doc store — behind the same
//! `wagon-core` traits, applies every write through one writer, and separates the
//! writer's view from the reader's view so `refresh` and `wait_for_offset` mean
//! what they will mean once `wagon-index` commits for real.
//!
//! Replace it by implementing [`Engine`](crate::Engine) over `WagonIndex`,
//! `MemCounterStore`, `MemDocStore`, `wagon_query::compile` and `wagon_collect`.
//! No route handler changes.

pub mod search;
mod stores;

pub use search::{tokenize, DocCtx};
pub use stores::{MemCounters, MemDocs};

use crate::engine::{
    AnalyzeRequest, AnalyzeResponse, AnalyzeToken, Created, Engine, ExplainRequest,
    ExplainResponse, ExprEngine, IndexInfo, IndexStats, NullLog, SnapshotCoverage, StoredDoc,
    WriteAck, WriteLog,
};
use crate::exprs::WagonExprEngine;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wagon_core::event::{Checkpoint, UpdateOp};
use wagon_core::query::Query;
use wagon_core::search::{Hit, SearchRequest, SearchResponse};
use wagon_core::store::{CounterStore, DocStore};
use wagon_core::suggest::{Candidates, Near, TermSuggest};
use wagon_core::{
    DocId, Document, IndexSchema, LogOffset, Result, Value, Version, WagonError, WriteEvent,
    WriteOp,
};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

type DocMap = BTreeMap<DocId, Document>;

/// One index: schema, the writer's documents, the reader's documents, and the
/// two stores that live outside the inverted index.
pub struct IndexState {
    /// Behind a lock because a schema grows: `add_fields` extends it in place,
    /// and every reader takes the lock for as long as it needs the definitions.
    pub schema: RwLock<IndexSchema>,
    counter_defaults: BTreeMap<String, Value>,
    /// What the writer has applied.
    live: RwLock<DocMap>,
    /// What readers see. Swapped wholesale on commit, like the real reader swap.
    committed: RwLock<Arc<DocMap>>,
    counters: MemCounters,
    docs: MemDocs,
    /// Next offset the writer will apply (i.e. count of events applied).
    applied: AtomicU64,
    /// Next offset readers can see.
    visible: AtomicU64,
}

impl IndexState {
    /// The document as a query sees it: with its id under the name the schema
    /// gives it, which is where a sort, a `term` or an aggregation looks.
    fn with_id(&self, mut doc: Document) -> Document {
        let name = self.schema.read().expect("schema lock").id_field.clone();
        doc.fields.insert(name, Value::Str(doc.id.to_string()));
        doc
    }

    fn new(schema: IndexSchema) -> Self {
        let counter_defaults = schema
            .counters
            .iter()
            .filter_map(|c| c.default.map(|d| (c.name.clone(), Value::F64(d))))
            .collect();
        IndexState {
            schema: RwLock::new(schema),
            counter_defaults,
            live: RwLock::new(BTreeMap::new()),
            committed: RwLock::new(Arc::new(BTreeMap::new())),
            counters: MemCounters::new(),
            docs: MemDocs::new(),
            applied: AtomicU64::new(0),
            visible: AtomicU64::new(0),
        }
    }

    fn commit(&self) {
        let snapshot = Arc::new(self.live.read().expect("live lock").clone());
        *self.committed.write().expect("committed lock") = snapshot;
        self.visible
            .store(self.applied.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    fn reader(&self) -> Arc<DocMap> {
        Arc::clone(&self.committed.read().expect("committed lock"))
    }

    fn stats(&self) -> IndexStats {
        IndexStats {
            num_docs: self.committed.read().expect("committed lock").len() as u64,
            num_doc_store_records: self.docs.count() as u64,
            doc_store_hits: self.docs.hit_miss().0,
            doc_store_misses: self.docs.hit_miss().1,
            num_counter_records: self.counters.len() as u64,
            last_offset: self.applied.load(Ordering::SeqCst),
            committed_offset: self.visible.load(Ordering::SeqCst),
        }
    }
}

/// On-disk form of one index, used by snapshot and restore.
#[derive(serde::Serialize, serde::Deserialize)]
struct IndexDump {
    schema: IndexSchema,
    docs: DocMap,
    applied: LogOffset,
}

pub struct MemEngine {
    indices: RwLock<BTreeMap<String, Arc<IndexState>>>,
    log: Arc<dyn WriteLog>,
    exprs: Arc<dyn ExprEngine>,
    ready: AtomicBool,
    /// Commit after every write. On by default so a bare `MemEngine` behaves like
    /// a toy store; the server turns it off and drives commits on a timer.
    auto_commit: AtomicBool,
    data_dir: Option<PathBuf>,
    /// The last snapshot taken or restored.
    last_snapshot: RwLock<Option<Checkpoint>>,
}

impl Default for MemEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MemEngine {
    pub fn new() -> Self {
        MemEngine {
            indices: RwLock::new(BTreeMap::new()),
            log: Arc::new(NullLog::default()),
            exprs: Arc::new(WagonExprEngine::new()),
            ready: AtomicBool::new(true),
            auto_commit: AtomicBool::new(true),
            data_dir: None,
            last_snapshot: RwLock::new(None),
        }
    }

    /// Point writes at a durable log. Wiring: `wagon_ingest::Wal`.
    pub fn with_log(mut self, log: Arc<dyn WriteLog>) -> Self {
        self.log = log;
        self
    }

    /// Supply the expression engine. Wiring: `wagon_expr::Expr`.
    pub fn with_exprs(mut self, exprs: Arc<dyn ExprEngine>) -> Self {
        self.exprs = exprs;
        self
    }

    pub fn with_data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(dir.into());
        self
    }

    /// Off while recovering, on once the WAL tail has been replayed.
    pub fn with_ready(self, ready: bool) -> Self {
        self.ready.store(ready, Ordering::SeqCst);
        self
    }

    pub fn with_auto_commit(self, on: bool) -> Self {
        self.auto_commit.store(on, Ordering::SeqCst);
        self
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::SeqCst);
    }

    /// Commit every index. The server's commit timer calls this.
    pub fn commit_all(&self) {
        for st in self.indices.read().expect("indices lock").values() {
            st.commit();
        }
    }

    fn state(&self, index: &str) -> Result<Arc<IndexState>> {
        self.indices
            .read()
            .expect("indices lock")
            .get(index)
            .cloned()
            .ok_or_else(|| WagonError::IndexNotFound(index.to_string()))
    }

    fn maybe_commit(&self, st: &IndexState) {
        if self.auto_commit.load(Ordering::SeqCst) {
            st.commit();
        }
    }

    /// Apply one op to the stores. Shared by the live write path and replay, so
    /// a replayed log produces byte-identical state.
    fn apply_op(&self, st: &IndexState, op: &WriteOp, ts: i64) -> Result<(Option<Version>, bool)> {
        match op {
            WriteOp::Index { doc, if_version } => {
                // The document store first, because it is the store that can
                // refuse: a failed compare-and-set must leave the index as it
                // was. One put, so the version returned is the version stored.
                let version = st.docs.put(&doc.id, source_json(doc), *if_version)?;
                let mut live = st.live.write().expect("live lock");
                let created = !live.contains_key(&doc.id);
                live.insert(doc.id.clone(), st.with_id(doc.clone()));
                Ok((Some(version), created))
            }
            WriteOp::Update {
                id,
                ops,
                upsert,
                if_version,
            } => {
                let mut live = st.live.write().expect("live lock");

                let (mut doc, created) = match live.get(id) {
                    Some(d) => (d.clone(), false),
                    None => match upsert {
                        Some(u) => {
                            let mut u = u.clone();
                            u.id = id.clone();
                            (u, true)
                        }
                        None => return Err(WagonError::DocNotFound(id.clone())),
                    },
                };
                apply_update_ops(&mut doc, ops)?;
                // The store goes first, as it does on `Index`, because it is
                // the only thing here that can refuse the precondition and a
                // refusal has to leave the live view exactly as it was. The
                // `live` write lock is still held across the call, so no
                // reader can see the two disagree. This is the only place
                // that holds both at once -- `Index` lets `put` return, and
                // with it the store lock, before it takes `live` -- so there
                // is no second order for this one to deadlock against.

                let version = st.docs.put(id, source_json(&doc), *if_version)?;
                live.insert(id.clone(), st.with_id(doc));
                Ok((Some(version), created))
            }
            WriteOp::Delete { id, if_version } => {
                if let Some(want) = *if_version {
                    // `actual: 0` for an absent record, as the document
                    // store itself reports it.
                    let have = st.docs.get(id)?.map_or(0, |(v, _)| v);

                    if have != want {
                        return Err(WagonError::VersionConflict {
                            id: id.to_string(),
                            expected: want,
                            actual: have,
                        });
                    }
                }
                let existed = st.live.write().expect("live lock").remove(id).is_some();
                st.counters.remove(id)?;
                let in_store = st.docs.delete(id)?;
                if !existed && !in_store {
                    return Err(WagonError::DocNotFound(id.clone()));
                }
                Ok((None, false))
            }

            WriteOp::Counters { id, ops } => {
                // Asked before the apply, because after it the record always
                // exists. A counter write is the one write whose "created"
                // cannot come from the document store: it never touches it.
                let created = !st.counters.has(id);
                st.counters.apply(id, ops)?;
                Ok((None, created))
            }
            WriteOp::DeleteByQuery { query } => {
                let victims: Vec<DocId> = {
                    let live = st.live.read().expect("live lock");
                    let counters = st.counters.snapshot_view();
                    let params = BTreeMap::new();
                    let m = search::Matcher {
                        counters: counters.as_ref(),
                        counter_defaults: &st.counter_defaults,
                        params: &params,
                        now_ms: ts,
                        exprs: self.exprs.as_ref(),
                    };
                    let mut v = Vec::new();
                    for (id, doc) in live.iter() {
                        if m.score(doc, query)?.is_some() {
                            v.push(id.clone());
                        }
                    }
                    v
                };
                let mut live = st.live.write().expect("live lock");
                for id in &victims {
                    live.remove(id);
                    let _ = st.counters.remove(id);
                    let _ = st.docs.delete(id);
                }
                Ok((None, false))
            }
            WriteOp::DocPut {
                id,
                value,
                if_version,
            } => {
                let created = st.docs.get(id)?.is_none();
                let version = st.docs.put(id, value.clone(), *if_version)?;
                Ok((Some(version), created))
            }
            WriteOp::DocDelete { id } => {
                if !st.docs.delete(id)? {
                    return Err(WagonError::DocNotFound(id.clone()));
                }
                Ok((None, false))
            }
        }
    }

    fn persist_schema(&self, schema: &IndexSchema) -> Result<()> {
        let Some(dir) = &self.data_dir else {
            return Ok(());
        };
        let dir = dir.join("schemas");
        std::fs::create_dir_all(&dir)?;
        let bytes =
            serde_json::to_vec_pretty(schema).map_err(|e| WagonError::Storage(e.to_string()))?;
        std::fs::write(dir.join(format!("{}.json", schema.name)), bytes)?;
        Ok(())
    }

    /// Re-create every declared index from `dir/schemas`, empty. Called at boot
    /// before the snapshot is restored and the log replayed, because index
    /// creation is not an event on the log.
    pub fn load_schemas(&self, dir: &Path) -> Result<usize> {
        let dir = dir.join("schemas");
        if !dir.is_dir() {
            return Ok(0);
        }
        let mut n = 0;
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let bytes = std::fs::read(&path)?;
            let schema: IndexSchema =
                serde_json::from_slice(&bytes).map_err(|e| WagonError::Storage(e.to_string()))?;
            let mut g = self.indices.write().expect("indices lock");
            g.entry(schema.name.clone())
                .or_insert_with(|| Arc::new(IndexState::new(schema)));
            n += 1;
        }
        Ok(n)
    }

    /// Dump every index, both stores and the log position under `dir`.
    /// Wiring: `wagon_snapshot::LocalSnapshotter`.
    pub fn persist_all(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        for (name, st) in self.indices.read().expect("indices lock").iter() {
            let idir = dir.join("indices").join(name);
            std::fs::create_dir_all(&idir)?;
            let dump = IndexDump {
                schema: st.schema.read().expect("schema lock").clone(),
                docs: st.live.read().expect("live lock").clone(),
                applied: st.applied.load(Ordering::SeqCst),
            };
            std::fs::write(
                idir.join("index.json"),
                serde_json::to_vec(&dump).map_err(|e| WagonError::Storage(e.to_string()))?,
            )?;
            st.counters.persist(&idir)?;
            st.docs.persist(&idir)?;
        }
        let cp = self.checkpoint();
        std::fs::write(
            dir.join("checkpoint.json"),
            serde_json::to_vec(&cp).map_err(|e| WagonError::Storage(e.to_string()))?,
        )?;
        *self.last_snapshot.write().expect("snapshot lock") = Some(cp);
        Ok(())
    }

    /// Load a dump written by [`MemEngine::persist_all`]. Returns the checkpoint
    /// so the caller knows where to resume the log.
    pub fn restore_all(&self, dir: &Path) -> Result<Checkpoint> {
        let idx_root = dir.join("indices");
        if idx_root.is_dir() {
            for entry in std::fs::read_dir(&idx_root)? {
                let entry = entry?;
                if !entry.path().is_dir() {
                    continue;
                }
                let idir = entry.path();
                let bytes = std::fs::read(idir.join("index.json"))?;
                let dump: IndexDump = serde_json::from_slice(&bytes)
                    .map_err(|e| WagonError::Storage(e.to_string()))?;
                let st = IndexState::new(dump.schema);
                let name = st.schema.read().expect("schema lock").name.clone();
                *st.live.write().expect("live lock") = dump.docs;
                st.applied.store(dump.applied, Ordering::SeqCst);
                st.counters.load(MemCounters::restore(&idir)?.all());
                st.docs.load(MemDocs::restore(&idir)?.all());
                st.commit();
                self.indices
                    .write()
                    .expect("indices lock")
                    .insert(name, Arc::new(st));
            }
        }
        let cp_path = dir.join("checkpoint.json");
        if cp_path.exists() {
            let bytes = std::fs::read(cp_path)?;
            let cp: Checkpoint =
                serde_json::from_slice(&bytes).map_err(|e| WagonError::Storage(e.to_string()))?;
            *self.last_snapshot.write().expect("snapshot lock") = Some(cp.clone());
            return Ok(cp);
        }
        Ok(Checkpoint::default())
    }
}

pub(crate) fn source_json(doc: &Document) -> serde_json::Value {
    serde_json::to_value(doc).unwrap_or(serde_json::Value::Null)
}

/// Field-level update semantics. Absent and null are the same to a reader, so
/// `set_if_absent` fires on both.
pub fn apply_update_ops(doc: &mut Document, ops: &[UpdateOp]) -> Result<()> {
    for op in ops {
        match op {
            UpdateOp::Set { field, value } => {
                doc.fields.insert(field.clone(), value.clone());
            }
            UpdateOp::SetIfAbsent { field, value } => {
                let absent = doc.fields.get(field).map(|v| v.is_null()).unwrap_or(true);
                if absent {
                    doc.fields.insert(field.clone(), value.clone());
                }
            }
            UpdateOp::Unset { field } => {
                doc.fields.remove(field);
            }
            UpdateOp::Incr { field, by } => {
                let cur = doc.get(field).as_f64().unwrap_or(0.0);
                doc.fields.insert(field.clone(), Value::F64(cur + by));
            }
            UpdateOp::AppendUnique { field, values } => {
                let mut cur: Vec<Value> = match doc.fields.get(field) {
                    Some(Value::Arr(a)) => a.clone(),
                    Some(Value::Null) | None => Vec::new(),
                    Some(other) => vec![other.clone()],
                };
                for v in values {
                    if !cur.contains(v) {
                        cur.push(v.clone());
                    }
                }
                doc.fields.insert(field.clone(), Value::Arr(cur));
            }
            UpdateOp::RemoveValues { field, values } => {
                if let Some(Value::Arr(a)) = doc.fields.get_mut(field) {
                    a.retain(|v| !values.contains(v));
                } else if doc
                    .fields
                    .get(field)
                    .map(|v| values.contains(v))
                    .unwrap_or(false)
                {
                    doc.fields.remove(field);
                }
            }
            UpdateOp::Trim { field, max } => {
                if let Some(Value::Arr(a)) = doc.fields.get_mut(field) {
                    if a.len() > *max {
                        let drop = a.len() - *max;
                        a.drain(0..drop);
                    }
                }
            }
        }
    }
    Ok(())
}

impl Engine for MemEngine {
    fn ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    fn list_indices(&self) -> Result<Vec<String>> {
        Ok(self
            .indices
            .read()
            .expect("indices lock")
            .keys()
            .cloned()
            .collect())
    }

    fn create_index(&self, schema: IndexSchema) -> Result<Created> {
        if schema.name.is_empty() {
            return Err(WagonError::Schema("index name must not be empty".into()));
        }
        if schema.field(&schema.id_field).is_none() {
            // The id field is implicit, but if it is declared it must be a keyword.
        } else if !matches!(
            schema.field(&schema.id_field).map(|f| &f.ftype),
            Some(wagon_core::FieldType::Keyword { .. })
        ) {
            return Err(WagonError::Schema(format!(
                "id field {:?} must be a keyword",
                schema.id_field
            )));
        }
        let mut g = self.indices.write().expect("indices lock");
        if let Some(existing) = g.get(&schema.name) {
            return if *existing.schema.read().expect("schema lock") == schema {
                Ok(Created::AlreadyIdentical)
            } else {
                Err(WagonError::AlreadyExists(format!(
                    "index {} exists with a different schema",
                    schema.name
                )))
            };
        }
        // Index creation is not a `WriteOp`, so it is not on the log: the
        // schema is written beside the data instead, and read back at boot
        // before the WAL is replayed.
        self.persist_schema(&schema)?;
        g.insert(schema.name.clone(), Arc::new(IndexState::new(schema)));
        Ok(Created::Yes)
    }

    /// Add fields to an index.
    ///
    /// The reference engine matches queries against the stored documents
    /// themselves rather than an inverted index, so there is nothing to rebuild:
    /// the documents already hold whatever the new field describes. The checks
    /// are the same ones the real engine makes, so that a caller cannot find one
    /// engine stricter than the other.
    fn add_fields(&self, index: &str, fields: Vec<wagon_core::schema::FieldDef>) -> Result<()> {
        let guard = self.indices.read().expect("indices lock");
        let entry = guard
            .get(index)
            .ok_or_else(|| WagonError::IndexNotFound(index.to_string()))?;
        let mut schema = entry.schema.write().expect("schema lock");
        let mut additions = Vec::new();
        for f in fields {
            match schema.fields.iter().find(|e| e.name == f.name) {
                Some(existing) if *existing == f => continue,
                Some(_) => {
                    return Err(WagonError::BadRequest(format!(
                        "field `{}` already exists in index `{index}` with a \
                         different definition. Changing what a field means for \
                         documents already written would be a guess about what \
                         they hold; create a new index and load it instead",
                        f.name
                    )))
                }
                None => additions.push(f),
            }
        }
        schema.fields.extend(additions);
        Ok(())
    }

    fn index_info(&self, index: &str) -> Result<IndexInfo> {
        let st = self.state(index)?;
        let schema = st.schema.read().expect("schema lock").clone();
        Ok(IndexInfo {
            schema,
            stats: st.stats(),
        })
    }

    fn delete_index(&self, index: &str) -> Result<()> {
        self.indices
            .write()
            .expect("indices lock")
            .remove(index)
            .ok_or_else(|| WagonError::IndexNotFound(index.to_string()))?;
        if let Some(dir) = &self.data_dir {
            let path = dir.join("schemas").join(format!("{index}.json"));
            if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    fn apply(&self, index: &str, op: WriteOp) -> Result<WriteAck> {
        let st = self.state(index)?;
        let mut event = WriteEvent {
            offset: 0,
            index: index.to_string(),
            ts: now_ms(),
            op,
            epoch: wagon_core::Epoch::none(),
        };
        // Append first: the log is the source of truth, and the offset it hands
        // back is what `?refresh=wait_for` waits on.
        let offset = self.log.append(&mut event)?;
        let (version, created) = self.apply_op(&st, &event.op, event.ts)?;
        st.applied.store(offset + 1, Ordering::SeqCst);
        self.maybe_commit(&st);
        Ok(WriteAck {
            offset,
            version,
            created,
        })
    }

    fn replay(&self, event: &WriteEvent) -> Result<()> {
        let st = self.state(&event.index)?;
        self.apply_op(&st, &event.op, event.ts)?;
        st.applied.store(event.offset + 1, Ordering::SeqCst);
        Ok(())
    }

    fn refresh(&self, index: &str) -> Result<()> {
        self.state(index)?.commit();
        Ok(())
    }

    fn wait_for_offset(&self, index: &str, offset: LogOffset, timeout_ms: u64) -> Result<()> {
        let st = self.state(index)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if st.visible.load(Ordering::SeqCst) > offset {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(WagonError::Timeout(timeout_ms));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn search(&self, req: &SearchRequest, deadline: Option<Instant>) -> Result<SearchResponse> {
        let started = Instant::now();
        crate::engine::refuse_unresolved_post_filter(req)?;
        let st = self.state(&req.index)?;
        req.check_search_after(&st.schema.read().expect("schema lock"))?;
        let docs = st.reader();
        let counters = st.counters.snapshot_view();
        let matcher = search::Matcher {
            counters: counters.as_ref(),
            counter_defaults: &st.counter_defaults,
            params: &req.params,
            now_ms: now_ms(),
            exprs: self.exprs.as_ref(),
        };

        let mut timed_out = false;
        let mut matched: Vec<(&Document, f32)> = Vec::new();
        for (n, doc) in docs.values().enumerate() {
            if n % 64 == 0 {
                if let Some(d) = deadline {
                    if Instant::now() >= d {
                        timed_out = true;
                        break;
                    }
                }
            }
            if let Some(score) = matcher.score(doc, &req.query)? {
                matched.push((doc, score));
            }
        }

        let mut hits: Vec<Hit> = Vec::with_capacity(matched.len());
        for (doc, score) in &matched {
            let mut sort_values = Vec::with_capacity(req.sort.len());
            for key in &req.sort {
                sort_values.push(matcher.sort_value(doc, key, *score)?);
            }
            hits.push(Hit {
                id: doc.id.clone(),
                score: *score,
                source: Some(project(
                    doc,
                    &req.source,
                    &req.source_exclude,
                    &st.schema.read().expect("schema lock"),
                )),
                sort_values,
                inner_hits: Vec::new(),
                highlight: Default::default(),
            });
        }
        hits.sort_by(|a, b| search::compare_hits(a, b, &req.sort));

        if let Some(collapse) = &req.collapse {
            hits = collapse_hits(hits, &docs, collapse.field.as_str(), collapse.inner_hits);
        }

        let total = hits.len();
        if !req.search_after.is_empty() {
            hits.retain(|h| search::is_after(h, &req.search_after, &req.sort));
        }
        let from = match &req.cursor {
            Some(c) => parse_cursor(c)?,
            None => req.from,
        };
        let page: Vec<Hit> = hits.into_iter().skip(from).take(req.size).collect();
        let next_cursor = if req.cursor.is_some() && from + page.len() < total {
            Some(format_cursor(from + page.len()))
        } else {
            None
        };

        let mut aggs = BTreeMap::new();
        for (name, agg) in &req.aggs {
            aggs.insert(
                name.clone(),
                search::aggregate(name, agg, &matched, &matcher)?,
            );
        }
        // `top_hits` is rendered as ids and scores by both engines, and the
        // bodies are filled by the same walk, so the two cannot disagree
        // about a document's `_source` -- which is the whole reason this
        // engine exists.
        {
            let schema_for_project = st.schema.read().unwrap().clone();
            let by_id: std::collections::HashMap<String, &Document> =
                docs.values().map(|d| (d.id.to_string(), d)).collect();
            crate::agg_source::fill_top_hits_source(&mut aggs, &|ids| {
                Ok(ids
                    .iter()
                    .map(|id| {
                        by_id.get(&id.to_string()).and_then(|d| {
                            serde_json::to_value(project(
                                d,
                                &req.source,
                                &req.source_exclude,
                                &schema_for_project,
                            ))
                            .ok()
                        })
                    })
                    .collect())
            })?;
        }

        Ok(SearchResponse {
            took_ms: started.elapsed().as_millis() as u64,
            total,
            timed_out,
            hits: page,
            aggs,
            cursor: next_cursor,
        })
    }

    fn count(&self, index: &str, query: &Query) -> Result<usize> {
        let st = self.state(index)?;
        let docs = st.reader();
        let counters = st.counters.snapshot_view();
        let params = BTreeMap::new();
        let matcher = search::Matcher {
            counters: counters.as_ref(),
            counter_defaults: &st.counter_defaults,
            params: &params,
            now_ms: now_ms(),
            exprs: self.exprs.as_ref(),
        };
        let mut n = 0;
        for doc in docs.values() {
            if matcher.score(doc, query)?.is_some() {
                n += 1;
            }
        }
        Ok(n)
    }

    fn analyze(&self, index: &str, req: &AnalyzeRequest) -> Result<AnalyzeResponse> {
        let st = self.state(index)?;
        let analyzer = match (&req.field, &req.analyzer) {
            (Some(f), _) => {
                let schema = st.schema.read().expect("schema lock");
                let def = schema
                    .field(f)
                    .ok_or_else(|| WagonError::BadRequest(format!("no such field: {f}")))?;
                match &def.ftype {
                    wagon_core::FieldType::Text { analyzer, .. } => analyzer.clone(),
                    wagon_core::FieldType::Keyword { .. } => "keyword".to_string(),
                    _ => return Err(WagonError::BadRequest(format!("field {f} is not analyzed"))),
                }
            }
            (None, Some(a)) => a.clone(),
            (None, None) => "standard".to_string(),
        };
        let tokens = if analyzer == "keyword" {
            vec![AnalyzeToken {
                token: req.text.clone(),
                start_offset: 0,
                end_offset: req.text.len(),
                position: 0,
            }]
        } else {
            search::tokenize(&req.text)
                .into_iter()
                .enumerate()
                .map(|(i, (token, s, e))| AnalyzeToken {
                    token,
                    start_offset: s,
                    end_offset: e,
                    position: i,
                })
                .collect()
        };
        Ok(AnalyzeResponse { analyzer, tokens })
    }

    fn suggest_local(
        &self,
        index: &str,
        specs: &BTreeMap<String, TermSuggest>,
        _only: Option<&[usize]>,
    ) -> Result<BTreeMap<String, Vec<Candidates>>> {
        let st = self.state(index)?;
        let docs = st.reader();
        let mut out = BTreeMap::new();
        for (name, spec) in specs {
            let keyword = {
                let schema = st.schema.read().expect("schema lock");
                let def = schema
                    .field(&spec.field)
                    .ok_or_else(|| WagonError::Query(format!("no such field: {}", spec.field)))?;
                match &def.ftype {
                    wagon_core::FieldType::Text { .. } => false,
                    wagon_core::FieldType::Keyword { .. } => true,
                    other => {
                        return Err(WagonError::Query(format!(
                            "field {} is {other:?}; suggestions need a text or keyword field",
                            spec.field
                        )))
                    }
                }
            };
            let mut held: BTreeMap<String, u64> = BTreeMap::new();
            for doc in docs.values() {
                for term in search::distinct_terms(doc, &spec.field, keyword) {
                    *held.entry(term).or_default() += 1;
                }
            }
            let words = if keyword {
                vec![(spec.text.clone(), 0, spec.text.len())]
            } else {
                search::tokenize(&spec.text)
            };
            let found = words.into_iter().map(|(term, start, end)| {
                let prefix: String = term.chars().take(spec.prefix_length).collect();
                let long_enough = term.chars().count() >= spec.min_word_length;
                let mut word = Candidates {
                    freq: held.get(&term).copied().unwrap_or(0),
                    near: held
                        .iter()
                        .filter(|(t, _)| long_enough && **t != term && t.starts_with(&prefix))
                        .filter_map(|(t, freq)| {
                            let edits = u8::try_from(wagon_core::suggest::edits(&term, t)).ok()?;
                            (edits <= spec.max_edits)
                                .then(|| (t.clone(), Near { edits, freq: *freq }))
                        })
                        .collect(),
                    term,
                    start,
                    end,
                };
                word.trim();
                word
            });
            out.insert(name.clone(), found.collect());
        }
        Ok(out)
    }

    fn explain(&self, index: &str, req: &ExplainRequest) -> Result<ExplainResponse> {
        let st = self.state(index)?;
        let docs = st.reader();
        let doc = docs
            .get(&req.id)
            .ok_or_else(|| WagonError::DocNotFound(req.id.clone()))?;
        let counters = st.counters.snapshot_view();
        let matcher = search::Matcher {
            counters: counters.as_ref(),
            counter_defaults: &st.counter_defaults,
            params: &req.params,
            now_ms: now_ms(),
            exprs: self.exprs.as_ref(),
        };
        let (score, explanation) = matcher.explain(doc, &req.query)?;
        Ok(ExplainResponse {
            id: req.id.clone(),
            matched: score.is_some(),
            score: score.unwrap_or(0.0),
            explanation,
        })
    }

    fn doc_get(&self, index: &str, id: &DocId) -> Result<Option<StoredDoc>> {
        let st = self.state(index)?;
        let schema = st.schema.read().expect("schema lock").clone();
        Ok(st.docs.get(id)?.map(|(version, mut source)| {
            hide_unstored(&schema, &mut source);
            StoredDoc {
                id: id.clone(),
                version,
                source,
            }
        }))
    }

    fn counters_get(&self, index: &str, id: &DocId) -> Result<crate::engine::DocCounters> {
        use wagon_core::schema::CounterType;

        let st = self.state(index)?;
        let stored = st.counters.all_for(id);
        // Every counter the index declares, not merely the ones this document
        // has been written with: a reader comparing two documents needs the
        // same keys in both, and a declared counter nobody has touched is not
        // absent to a query -- it reads as its default.
        let counters = st
            .schema
            .read()
            .expect("schema lock")
            .counters
            .iter()
            .map(|def| {
                let value = stored.get(&def.name).cloned().unwrap_or(match def.ctype {
                    CounterType::I64Set => Value::Arr(Vec::new()),
                    _ => def.default.map_or(Value::Null, Value::F64),
                });
                (def.name.clone(), value)
            })
            .collect();
        Ok(crate::engine::DocCounters {
            found: st.counters.has(id),
            counters,
        })
    }

    fn doc_mget(&self, index: &str, ids: &[DocId]) -> Result<Vec<Option<StoredDoc>>> {
        let st = self.state(index)?;
        let schema = st.schema.read().expect("schema lock").clone();
        Ok(st
            .docs
            .mget(ids)?
            .into_iter()
            .zip(ids)
            .map(|(rec, id)| {
                rec.map(|(version, mut source)| {
                    hide_unstored(&schema, &mut source);
                    StoredDoc {
                        id: id.clone(),
                        version,
                        source,
                    }
                })
            })
            .collect())
    }

    fn snapshot(&self) -> Result<String> {
        let dir = self
            .data_dir
            .clone()
            .ok_or_else(|| WagonError::Storage("no data dir configured".into()))?;
        let id = format!("snapshot-{}", now_ms());
        let target = dir.join("snapshots").join(&id);
        self.log.sync()?;
        self.persist_all(&target)?;
        Ok(id)
    }

    fn checkpoint(&self) -> Checkpoint {
        let mut offsets = BTreeMap::new();
        offsets.insert("wal".to_string(), self.log.next_offset());
        Checkpoint {
            offsets,
            taken_at: now_ms(),
        }
    }

    fn last_snapshot(&self) -> SnapshotCoverage {
        let mut coverage = SnapshotCoverage::default();
        let last = self.last_snapshot.read().expect("snapshot lock").clone();
        coverage.add("wal", last.as_ref(), self.log.next_offset());
        coverage
    }
}

/// Remove the fields the mapping marks `stored: false`.
///
/// The twin of `hide_unstored` in the Tantivy engine, for the same reason:
/// `stored` is documented as *returned in `_source`* and was deciding
/// nothing on the read path. Both engines serve the same API and had the
/// same hole, and a fix in only one of them is a difference in behaviour
/// between two engines that are supposed to be interchangeable.
pub(crate) fn hide_unstored(
    schema: &wagon_core::schema::IndexSchema,
    json: &mut serde_json::Value,
) {
    let Some(map) = json.as_object_mut() else {
        return;
    };
    for f in &schema.fields {
        if !f.stored && f.name != schema.id_field {
            map.remove(&f.name);
        }
    }
}

/// `_source` for a hit: the document as it was written, id included, minus
/// anything the mapping marks `stored: false`.
///
/// `Document` keeps the id outside `fields`, so it has to be put back. Leaving
/// it out made search disagree with `GET /{index}/_doc/{id}`, which returns the
/// stored body whole -- the same document had two different `_source` values
/// depending on how it was fetched, and only one of them matched Elasticsearch.
pub(crate) fn project(
    doc: &Document,
    source: &[String],
    exclude: &[String],
    schema: &wagon_core::schema::IndexSchema,
) -> BTreeMap<String, Value> {
    let id_field = schema.id_field.as_str();
    let id = Value::Str(doc.id.to_string());
    let mut out: BTreeMap<String, Value> = if source.is_empty() {
        let mut out = doc.fields.clone();
        out.insert(id_field.to_string(), id);
        out
    } else {
        source
            .iter()
            .filter_map(|f| {
                if f == id_field {
                    Some((f.clone(), id.clone()))
                } else {
                    doc.fields.get(f).map(|v| (f.clone(), v.clone()))
                }
            })
            .collect()
    };
    // `excludes` is applied after `includes`, as in Elasticsearch, so a field
    // named in both is left out.
    out.retain(|k, _| !exclude.iter().any(|e| e == k));
    out.retain(|k, _| k == id_field || !schema.fields.iter().any(|f| &f.name == k && !f.stored));
    out
}

fn collapse_hits(hits: Vec<Hit>, docs: &DocMap, field: &str, inner: Option<usize>) -> Vec<Hit> {
    let mut out: Vec<Hit> = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for hit in hits {
        let key = docs
            .get(&hit.id)
            .map(|d| d.get(field))
            .map(|v| match v.iter_values().next() {
                Some(Value::Str(s)) => s.clone(),
                Some(other) => serde_json::to_string(&other.clone()).unwrap_or_default(),
                None => String::new(),
            })
            .unwrap_or_default();
        match seen.get(&key) {
            None => {
                seen.insert(key, out.len());
                out.push(hit);
            }
            Some(&idx) => {
                if let Some(limit) = inner {
                    if out[idx].inner_hits.len() < limit {
                        out[idx].inner_hits.push(hit);
                    }
                }
            }
        }
    }
    out
}

fn parse_cursor(c: &str) -> Result<usize> {
    #[derive(serde::Deserialize)]
    struct C {
        after: usize,
    }
    if c.is_empty() || c == "*" {
        return Ok(0);
    }
    serde_json::from_str::<C>(c)
        .map(|c| c.after)
        .map_err(|_| WagonError::BadRequest(format!("malformed cursor: {c}")))
}

fn format_cursor(after: usize) -> String {
    format!("{{\"after\":{after}}}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wagon_core::CounterOp;

    fn schema(name: &str) -> IndexSchema {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "fields": [
                {"name": "title", "type": "text"},
                {"name": "lang", "type": "keyword"},
                {"name": "views", "type": "i64", "fast": true}
            ],
            "counters": [{"name": "likes", "type": "i64", "default": 0.0}]
        }))
        .unwrap()
    }

    fn doc(id: &str, title: &str, lang: &str) -> Document {
        Document::new(id)
            .with("title", Value::Str(title.into()))
            .with("lang", Value::Str(lang.into()))
    }

    #[test]
    fn index_then_search() {
        let e = MemEngine::new();
        e.create_index(schema("posts")).unwrap();
        e.apply(
            "posts",
            WriteOp::Index {
                doc: doc("1", "hello world", "en"),
                if_version: None,
            },
        )
        .unwrap();
        let req: SearchRequest = serde_json::from_value(serde_json::json!({
            "index": "posts",
            "query": {"type": "match", "field": "title", "text": "world"}
        }))
        .unwrap();
        let res = e.search(&req, None).unwrap();
        assert_eq!(res.total, 1);
        assert_eq!(res.hits[0].id, "1");
    }

    #[test]
    fn counters_do_not_need_a_commit() {
        let e = MemEngine::new().with_auto_commit(false);
        e.create_index(schema("posts")).unwrap();
        e.apply(
            "posts",
            WriteOp::Index {
                doc: doc("1", "a", "en"),
                if_version: None,
            },
        )
        .unwrap();
        e.refresh("posts").unwrap();
        e.apply(
            "posts",
            WriteOp::Counters {
                id: "1".into(),
                ops: vec![CounterOp::Incr {
                    name: "likes".into(),
                    by: 4.0,
                }],
            },
        )
        .unwrap();
        let req: SearchRequest = serde_json::from_value(serde_json::json!({
            "index": "posts",
            "sort": [{"field": "likes", "desc": true}]
        }))
        .unwrap();
        let res = e.search(&req, None).unwrap();
        assert_eq!(res.hits[0].sort_values[0], Value::F64(4.0));
    }

    #[test]
    fn writes_are_invisible_until_commit() {
        let e = MemEngine::new().with_auto_commit(false);
        e.create_index(schema("posts")).unwrap();
        let ack = e
            .apply(
                "posts",
                WriteOp::Index {
                    doc: doc("1", "a", "en"),
                    if_version: None,
                },
            )
            .unwrap();
        assert_eq!(e.count("posts", &Query::MatchAll).unwrap(), 0);
        // The doc store is immediately consistent even so.
        assert!(e.doc_get("posts", &"1".to_string()).unwrap().is_some());
        e.refresh("posts").unwrap();
        assert_eq!(e.count("posts", &Query::MatchAll).unwrap(), 1);
        e.wait_for_offset("posts", ack.offset, 100).unwrap();
    }

    #[test]
    fn snapshot_restore_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let e = MemEngine::new().with_data_dir(dir.path());
        e.create_index(schema("posts")).unwrap();
        e.apply(
            "posts",
            WriteOp::Index {
                doc: doc("1", "hello", "en"),
                if_version: None,
            },
        )
        .unwrap();
        e.apply(
            "posts",
            WriteOp::Counters {
                id: "1".into(),
                ops: vec![CounterOp::Incr {
                    name: "likes".into(),
                    by: 2.0,
                }],
            },
        )
        .unwrap();
        let id = e.snapshot().unwrap();

        let e2 = MemEngine::new();
        e2.restore_all(&dir.path().join("snapshots").join(&id))
            .unwrap();
        assert_eq!(e2.count("posts", &Query::MatchAll).unwrap(), 1);
        let st = e2.state("posts").unwrap();
        assert_eq!(st.counters.get(&"1".to_string(), "likes"), Value::F64(2.0));
    }

    #[test]
    fn update_requires_a_document_or_an_upsert() {
        let e = MemEngine::new();
        e.create_index(schema("posts")).unwrap();
        let err = e
            .apply(
                "posts",
                WriteOp::Update {
                    id: "missing".into(),
                    ops: vec![],
                    upsert: None,
                    if_version: None,
                },
            )
            .unwrap_err();
        assert_eq!(err.status_code(), 404);
    }
}
