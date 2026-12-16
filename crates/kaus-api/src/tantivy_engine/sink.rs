//! The [`IndexSink`] the single writer routes document writes through.
//!
//! `kaus_ingest::KausIndexSink` is the plain adapter onto `KausIndex`. This one
//! wraps it and adds the two things the HTTP contract needs and the plain
//! adapter deliberately does not know about:
//!
//! * **Write-through to the document store.** SPEC's architecture has three
//!   stores per index, and `GET /_doc/{id}` is defined as a document-store read
//!   that is immediately consistent — it must not wait for an index commit. The
//!   writer on its own routes `WriteOp::Index` to the index only, so an indexed
//!   document would be searchable and yet absent from `_doc/{id}` and from
//!   `_source` on a hit. Writing the record here keeps `MemEngine`'s behaviour,
//!   which is the contract the route tests pin, and keeps it on the replay path
//!   too: the write-through happens inside the writer, so a restored snapshot
//!   plus a replayed log reproduces it exactly.
//!
//! * **Document-store cleanup on `delete_by_query`.** The index deletion is a
//!   Tantivy `delete_query`; the matching ids have to be resolved by running the
//!   query, so the records can be dropped too. A document written earlier in the
//!   same commit window is not visible to a reader, so the index is committed
//!   first — otherwise a bulk that indexes and then deletes by query leaves the
//!   document out of the index and still in the document store, where
//!   `GET /_doc/{id}` would keep serving it. A delete-by-query is a retention
//!   operation, not a hot path, so paying a commit for that is the right trade.

use kaus_core::event::UpdateOp;
use kaus_core::query::Query;
use kaus_core::store::DocStore;
use kaus_core::{DocId, Document, KausError, Result, Version};
use kaus_docstore::MemDocStore;
use kaus_index::KausIndex;
use kaus_ingest::{IndexSink, KausIndexSink};
use std::path::Path;
use std::sync::Arc;
use tantivy::collector::DocSetCollector;

/// Serialise a document the way the document store holds it: the flattened
/// `{"id": ..., <fields>}` form a caller `POST`ed.
pub(crate) fn source_json(doc: &Document) -> serde_json::Value {
    serde_json::to_value(doc).unwrap_or(serde_json::Value::Null)
}

pub struct EngineSink {
    inner: KausIndexSink,
    docs: Arc<MemDocStore>,
    /// Whether this sink is still replaying a log at startup, in which case
    /// the document store cannot be trusted to know what the index holds.
    ///
    /// The index's segments are on disk whether or not a snapshot was taken;
    /// the store's records are only in the snapshot. Reopen after a hard stop
    /// and the index is ahead of the store, so a replayed write looks new to
    /// the store for a document the index already has -- and the index ends up
    /// with two copies. Starts `true`, cleared once the tail is replayed.
    replaying: std::sync::atomic::AtomicBool,
}

impl EngineSink {
    pub fn new(
        index: Arc<KausIndex>,
        dir: impl Into<std::path::PathBuf>,
        docs: Arc<MemDocStore>,
    ) -> Self {
        EngineSink {
            inner: KausIndexSink::new(index, dir),
            docs,
            replaying: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The log's tail is replayed; from here the store and the index move
    /// together, so the store's answer about a document is the index's too.
    pub fn done_replaying(&self) {
        self.replaying
            .store(false, std::sync::atomic::Ordering::Release);
    }

    fn index(&self) -> &Arc<KausIndex> {
        self.inner.index()
    }

    /// Ids matching `query`, including documents written in this commit window.
    fn matching_ids(&self, query: &Query) -> Result<Vec<DocId>> {
        // A reader only sees committed documents; see the module docs.
        self.index().wait_for_commit()?;
        let reader = self.index().reader();
        let ctx = kaus_query::QueryCtx::from_reader(&reader).with_now_ms(kaus_ingest::now_ms());
        let compiled = kaus_query::compile(query, &ctx)?;
        let addresses = reader
            .searcher()
            .search(compiled.as_ref(), &DocSetCollector)
            .map_err(|e| KausError::Internal(format!("delete_by_query: {e}")))?;
        let mut ids = Vec::with_capacity(addresses.len());
        for address in addresses {
            ids.push(reader.document_at(address)?.id);
        }
        Ok(ids)
    }

    /// Give an evicted record back to the store before writing to it.
    ///
    /// Cheap and skipped entirely when the store is unbounded, which is the
    /// default: there, a miss means the document does not exist and an index
    /// lookup on every first write of an id would be pure cost.
    fn hydrate_for_write(&self, id: &DocId) -> Result<()> {
        if !self.docs.is_bounded() || self.docs.get(id)?.is_some() {
            return Ok(());
        }
        let Some((doc, Some(version))) =
            self.index().reader().get_document_versioned(id.as_str())?
        else {
            // Either the document genuinely does not exist, or it predates
            // the version column. In the first case there is nothing to
            // hydrate and `put` is right to start at version one. In the
            // second, `doc_get` refuses loudly rather than guessing, and the
            // same reasoning applies here: without the version there is
            // nothing faithful to restore.
            return Ok(());
        };
        self.docs.hydrate(id, version, source_json(&doc))?;
        Ok(())
    }
}

impl IndexSink for EngineSink {
    fn index_doc(&self, doc: &Document, if_version: Option<Version>) -> Result<()> {
        // Validate first. Conversion to a Tantivy document is pure, so this
        // rejects a document the index would refuse before anything is
        // written -- otherwise a schema error would leave a document-store
        // record for a document that was never indexed.
        self.index().validate_doc(doc)?;
        // If the store is a bounded cache, a record it does not hold may
        // simply have been evicted, and `put` derives the next version from
        // what it holds. Against an evicted record a compare-and-set would
        // compare against nothing and refuse, and an unconditional write
        // would reset the version to one -- silently, which is worse. So
        // give the record back first, from the index, which has it.
        self.hydrate_for_write(&doc.id)?;
        // Then the document store, because it is the store that can refuse a
        // compare-and-set, and a failed one must leave the index untouched. It
        // writes exactly once, so the version reported is the version stored.
        let source = source_json(doc);
        // Kept only when the store may evict, because it is a second copy of
        // every body on disk and nothing else reads it.
        let stored_source = if self.docs.is_bounded() {
            Some(serde_json::to_string(&source).map_err(|e| {
                kaus_core::KausError::Internal(format!("serialising document body: {e}"))
            })?)
        } else {
            None
        };
        let version = self.docs.put(&doc.id, source, if_version)?;
        // Version 1 means the store had no record of this id, so the index has
        // nothing to replace and the tombstone a replace writes is pure cost:
        // Tantivy keeps deletes in a queue belonging to the index that every
        // writer feeding it contends on. The store decided this under its own
        // lock as part of the write that just happened, so there is no second
        // lookup and no window for the answer to go stale -- once the store
        // and the index are in step, which is what `replaying` is about.
        // The version goes into the index with the document, so that a
        // record evicted from the resident id map can be rebuilt whole --
        // body and version both -- without which a compare-and-set against
        // an evicted document would have to refuse or guess.
        let stored_source = stored_source.as_deref();
        if version == 1 && !self.replaying.load(std::sync::atomic::Ordering::Acquire) {
            self.index()
                .index_doc_new_versioned(doc, version, stored_source)?;
        } else {
            self.index()
                .index_doc_versioned(doc, version, stored_source)?;
        }
        Ok(())
    }

    fn update_doc(&self, id: &DocId, ops: &[UpdateOp], upsert: Option<&Document>) -> Result<()> {
        self.inner.update_doc(id, ops, upsert)?;
        // `get_document` reads the writer's uncommitted cache first, so this is
        // the merged document the update just produced.
        if let Some(merged) = self.index().get_document(id)? {
            self.docs.put(id, source_json(&merged), None)?;
        }
        Ok(())
    }

    fn delete_doc(&self, id: &DocId) -> Result<()> {
        self.inner.delete_doc(id)?;
        self.docs.delete(id)?;
        Ok(())
    }

    fn delete_by_query(&self, query: &Query) -> Result<()> {
        for id in self.matching_ids(query)? {
            self.docs.delete(&id)?;
        }
        self.inner.delete_by_query(query)
    }

    fn commit(&self) -> Result<()> {
        self.inner.commit()?;
        // The index can now answer for everything written before this point,
        // so the document store may evict those records if it has a cap.
        // After the commit, never before: releasing a record the index
        // cannot yet serve would turn an acknowledged write into a missing
        // document, and nothing downstream can detect that.
        self.docs
            .committed_through(self.index().generation().saturating_sub(1));
        Ok(())
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        self.inner.persist(dir)
    }
}
