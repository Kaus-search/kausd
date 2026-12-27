//! The [`IndexSink`] the single writer routes document writes through.
//!
//! `wagon_ingest::WagonIndexSink` is the plain adapter onto `WagonIndex`. This one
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

use std::path::Path;
use std::sync::Arc;
use tantivy::collector::DocSetCollector;
use wagon_core::event::UpdateOp;
use wagon_core::query::Query;
use wagon_core::store::DocStore;
use wagon_core::{DocId, Document, Result, Version, WagonError};
use wagon_docstore::MemDocStore;
use wagon_index::WagonIndex;
use wagon_ingest::{IndexSink, WagonIndexSink};

/// Serialise a document the way the document store holds it: the flattened
/// `{"id": ..., <fields>}` form a caller `POST`ed.
pub(crate) fn source_json(doc: &Document) -> serde_json::Value {
    serde_json::to_value(doc).unwrap_or(serde_json::Value::Null)
}

pub struct EngineSink {
    inner: WagonIndexSink,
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
        index: Arc<WagonIndex>,
        dir: impl Into<std::path::PathBuf>,
        docs: Arc<MemDocStore>,
    ) -> Self {
        EngineSink {
            inner: WagonIndexSink::new(index, dir),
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

    fn index(&self) -> &Arc<WagonIndex> {
        self.inner.index()
    }

    /// Ids matching `query`, including documents written in this commit window.
    fn matching_ids(&self, query: &Query) -> Result<Vec<DocId>> {
        // A reader only sees committed documents; see the module docs.
        self.index().wait_for_commit()?;
        let reader = self.index().reader();
        let ctx = wagon_query::QueryCtx::from_reader(&reader).with_now_ms(wagon_ingest::now_ms());
        let compiled = wagon_query::compile(query, &ctx)?;
        let addresses = reader
            .searcher()
            .search(compiled.as_ref(), &DocSetCollector)
            .map_err(|e| WagonError::Internal(format!("delete_by_query: {e}")))?;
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
        let Some((doc, Some(version), source)) = self
            .index()
            .reader()
            .get_document_rebuildable(id.as_str())?
        else {
            // Either the document genuinely does not exist, or it predates
            // the version column. In the first case there is nothing to
            // hydrate and `put` is right to start at version one. In the
            // second, `doc_get` refuses loudly rather than guessing, and the
            // same reasoning applies here: without the version there is
            // nothing faithful to restore.
            return Ok(());
        };
        // The verbatim body when the index has one, which it does whenever
        // this store may evict, for the two reasons `rebuild_from_index`
        // gives on the read path: a document rebuilt from typed fields comes
        // back with a one-element array where a scalar went in, and without
        // every field the mapping declares `stored: false`. Hydrating from
        // the reconstruction would hand `update_doc` below exactly the lossy
        // copy it reads the store to avoid.
        let body = match source {
            Some(text) => serde_json::from_str(&text).map_err(|e| {
                WagonError::Storage(format!("stored body for `{id}` is not valid JSON: {e}"))
            })?,
            None => source_json(&doc),
        };
        self.docs.hydrate(id, version, body)?;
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
                wagon_core::WagonError::Internal(format!("serialising document body: {e}"))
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

    /// Read-modify-write, with the read from the **document store** rather
    /// than from the index.
    ///
    /// `WagonIndex::update_doc` reads the index, which can only give back
    /// what it stores, so a field declared `stored: false` was missing from
    /// the document the update reindexed and was dropped: the update
    /// returned 200, the field stopped matching, and nothing in the response
    /// said a field had gone. The store has kept the whole body all along
    /// for exactly this reason -- `hide_unstored` on the read path is what
    /// keeps the flag's promise, not a partial body -- and the update simply
    /// never read it.
    ///
    /// The loss was also intermittent, which is the worst way to meet it:
    /// `get_document` answers from the writer's uncommitted-write cache
    /// first, and that cache holds whole documents, so an update that
    /// followed its write inside one commit window kept the field and the
    /// same pair of requests a commit later did not.
    ///
    /// Refusing the update instead was the alternative -- an unstored field
    /// cannot survive a read-modify-write *of the index* -- but it would
    /// refuse a whole class of correct requests to protect a copy of the
    /// document that exists and is complete three lines away.
    fn update_doc(
        &self,
        id: &DocId,
        ops: &[UpdateOp],
        upsert: Option<&Document>,
        if_version: Option<Version>,
    ) -> Result<()> {
        // Against a bounded store the record may merely have been evicted;
        // this puts it back, from the verbatim body the index keeps whenever
        // eviction is possible.
        self.hydrate_for_write(id)?;
        let mut doc = match self.docs.get(id)? {
            Some((_, source)) => serde_json::from_value::<Document>(source).map_err(|e| {
                WagonError::Internal(format!("stored body for `{id}` is not a document: {e}"))
            })?,
            // No record. Until `done_replaying` the index can be ahead of
            // the store -- segments are on disk, records are only in the
            // snapshot -- so fall back to what the index can rebuild rather
            // than calling a document missing that is plainly there. That
            // rebuild is the lossy one, and it is still better than a replay
            // that fails; after replay this arm is unreachable, because
            // every write that reaches the index goes through the store.
            None => match self.index().get_document(id)? {
                Some(doc) => doc,
                None => match upsert {
                    Some(seed) => {
                        let mut seed = seed.clone();
                        seed.id.clone_from(id);
                        seed
                    }
                    None => return Err(WagonError::DocNotFound(id.clone())),
                },
            },
        };
        doc.id.clone_from(id);
        self.index().apply_update_ops(&mut doc, ops)?;
        // From here this is an ordinary whole-document write and takes the
        // same steps as one, in the same order: validate before the store is
        // touched, then the store, then the index carrying the version and
        // the body. The old path wrote neither of those two into the index,
        // so a bounded store could not rebuild a document it had ever
        // updated -- `_doc/{id}` on an evicted one answered with the error
        // about predating the version column.
        //
        // Always the replacing variant, including on an upsert that creates
        // the document and so writes version 1. `index_doc` skips the
        // tombstone in that case for indexing throughput; here it would save
        // one delete on a path that has already done a store read and an op
        // apply, and it would buy that with a duplicate document any time
        // the store and the index disagreed about whether the id is new.
        self.index().validate_doc(&doc)?;
        let source = source_json(&doc);
        let stored_source = if self.docs.is_bounded() {
            Some(
                serde_json::to_string(&source)
                    .map_err(|e| WagonError::Internal(format!("serialising document body: {e}")))?,
            )
        } else {
            None
        };
        // The precondition goes to the store, which is the only thing that
        // can refuse one, and it refuses before the index is touched. It is
        // checked here rather than against the version read at the top of
        // this function because that read and this write must be one
        // decision: the store takes its own lock for the compare-and-set,
        // and a check up there would be a separate decision that the write
        // down here could not honour.
        let version = self.docs.put(id, source, if_version)?;
        self.index()
            .index_doc_versioned(&doc, version, stored_source.as_deref())?;
        Ok(())
    }

    fn delete_doc(&self, id: &DocId, if_version: Option<Version>) -> Result<()> {
        // Check before either store is touched. A delete that removed the
        // index entry and then refused on the store would leave a document
        // that reads as present and matches nothing.
        //
        // The check and the delete are two steps rather than one atomic
        // compare-and-delete, which is sound only because every write
        // reaches this sink from the single writer that drains the log: no
        // second write can land between them. If writes are ever applied
        // from more than one thread, this needs to move into the store.

        if let Some(want) = if_version {
            // A bounded store may merely have evicted the record; put it
            // back from the index before concluding the document is gone,
            // exactly as the write paths do.
            self.hydrate_for_write(id)?;
            // `actual: 0` for an absent record is the document store's own
            // convention for this error, and it is kept here so a client
            // sees one shape whichever path refused it.
            let have = self.docs.get(id)?.map_or(0, |(v, _)| v);
            if have != want {
                return Err(WagonError::VersionConflict {
                    id: id.to_string(),
                    expected: want,
                    actual: have,
                });
            }
        }

        self.inner.delete_doc(id, None)?;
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
