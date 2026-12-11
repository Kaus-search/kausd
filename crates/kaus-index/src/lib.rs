//! Tantivy index wrapper: schema translation, writer, commit cadence and atomic
//! reader swap.
//!
//! The public API below is fixed: other crates compile against it.

use kaus_core::event::UpdateOp;
use kaus_core::{DocId, Document, IndexSchema, Result};
use std::path::Path;
use std::sync::Arc;

/// One open index: a Tantivy index, its writer and the current reader.
pub struct KausIndex {
    schema: IndexSchema,
}

/// A point-in-time reader. Queries run against one of these, so a request sees a
/// consistent view even while writes continue.
#[derive(Clone)]
pub struct IndexReader {
    pub(crate) inner: Arc<ReaderInner>,
}

pub struct ReaderInner;

impl KausIndex {
    /// Open or create an index under `dir`.
    pub fn open(dir: &Path, schema: IndexSchema) -> Result<Self> {
        let _ = dir;
        Ok(KausIndex { schema })
    }

    pub fn schema(&self) -> &IndexSchema {
        &self.schema
    }

    /// Replace any document with this id.
    pub fn index_doc(&self, doc: &Document) -> Result<()> {
        let _ = doc;
        unimplemented!("kaus-index: index_doc")
    }

    /// Read-modify-write a document. `upsert` supplies the document when absent.
    pub fn update_doc(&self, id: &DocId, ops: &[UpdateOp], upsert: Option<&Document>) -> Result<()> {
        let _ = (id, ops, upsert);
        unimplemented!("kaus-index: update_doc")
    }

    pub fn delete_doc(&self, id: &DocId) -> Result<()> {
        let _ = id;
        unimplemented!("kaus-index: delete_doc")
    }

    /// Make every write so far visible to new readers.
    pub fn commit(&self) -> Result<()> {
        unimplemented!("kaus-index: commit")
    }

    /// Current reader. Cheap: clones an Arc.
    pub fn reader(&self) -> IndexReader {
        unimplemented!("kaus-index: reader")
    }

    pub fn num_docs(&self) -> u64 {
        0
    }
}
