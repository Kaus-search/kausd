//! Test doubles for the three stores.
//!
//! Public on purpose: `wagon-snapshot` tests the same write path from the other
//! side and needs the same doubles, and a second copy of them would drift. They
//! are deliberately simple — a `BTreeMap` behind a mutex — and exist so the
//! durability logic can be tested without a Tantivy directory or a real
//! document store. Nothing in the engine's request path should use them.

use crate::writer::IndexSink;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::path::Path;
use wagon_core::event::UpdateOp;
use wagon_core::store::DocStore;
use wagon_core::{DocId, Document, Query, Result, Value, Version, WagonError};

/// An [`IndexSink`] that keeps documents in a map and records what it was asked
/// to do. `persist`/`restore` write the map as JSON, which is enough for the
/// snapshot tests to prove the index came back at the same instant as the other
/// two stores.
#[derive(Default)]
pub struct RecordingIndex {
    state: Mutex<IndexState>,
    log: Mutex<CallLog>,
}

#[derive(Default)]
struct IndexState {
    docs: BTreeMap<DocId, BTreeMap<String, Value>>,
    /// Documents written but not yet committed; `commit` folds them in, which
    /// is what makes "persist without committing would lose writes" testable.
    pending: BTreeMap<DocId, Option<BTreeMap<String, Value>>>,
}

#[derive(Default)]
struct CallLog {
    indexed: Vec<DocId>,
    /// The precondition each `index_doc` carried, so a test can prove one is
    /// passed through rather than dropped on the way to the document store.
    if_versions: Vec<Option<wagon_core::Version>>,
    updated: Vec<DocId>,
    deleted: Vec<DocId>,
    calls: usize,
    commits: usize,
}

impl RecordingIndex {
    pub fn indexed(&self) -> Vec<DocId> {
        self.log.lock().indexed.clone()
    }
    pub fn if_versions(&self) -> Vec<Option<wagon_core::Version>> {
        self.log.lock().if_versions.clone()
    }
    pub fn updated(&self) -> Vec<DocId> {
        self.log.lock().updated.clone()
    }
    pub fn deleted(&self) -> Vec<DocId> {
        self.log.lock().deleted.clone()
    }
    /// Total index-touching calls, excluding commits.
    pub fn calls(&self) -> usize {
        self.log.lock().calls
    }
    pub fn commits(&self) -> usize {
        self.log.lock().commits
    }

    /// Committed documents, as a reader would see them.
    pub fn docs(&self) -> BTreeMap<DocId, BTreeMap<String, Value>> {
        self.state.lock().docs.clone()
    }

    pub fn get(&self, id: &str) -> Option<BTreeMap<String, Value>> {
        self.state.lock().docs.get(id).cloned()
    }

    pub fn num_docs(&self) -> usize {
        self.state.lock().docs.len()
    }

    pub fn restore(dir: &Path) -> Result<Self> {
        let path = dir.join("docs.json");
        let docs: BTreeMap<DocId, BTreeMap<String, Value>> = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path)?)?
        } else {
            BTreeMap::new()
        };
        Ok(RecordingIndex {
            state: Mutex::new(IndexState {
                docs,
                pending: BTreeMap::new(),
            }),
            log: Mutex::new(CallLog::default()),
        })
    }
}

impl IndexSink for RecordingIndex {
    fn index_doc(&self, doc: &Document, if_version: Option<wagon_core::Version>) -> Result<()> {
        {
            let mut log = self.log.lock();
            log.indexed.push(doc.id.clone());
            log.if_versions.push(if_version);
            log.calls += 1;
        }
        self.state
            .lock()
            .pending
            .insert(doc.id.clone(), Some(doc.fields.clone()));
        Ok(())
    }

    fn update_doc(
        &self,
        id: &DocId,
        ops: &[UpdateOp],
        upsert: Option<&Document>,
        if_version: Option<Version>,
    ) -> Result<()> {
        if if_version.is_some() {
            return Err(WagonError::BadRequest(
                "this sink keeps no versions, so it cannot honour if_version".into(),
            ));
        }
        {
            let mut log = self.log.lock();
            log.updated.push(id.clone());
            log.calls += 1;
        }
        let mut state = self.state.lock();
        let current = state
            .pending
            .get(id)
            .cloned()
            .unwrap_or_else(|| state.docs.get(id).cloned());
        let mut fields = match (current, upsert) {
            (Some(f), _) => f,
            (None, Some(u)) => u.fields.clone(),
            (None, None) => return Err(WagonError::DocNotFound(id.clone())),
        };
        for op in ops {
            match op {
                UpdateOp::Set { field, value } => {
                    fields.insert(field.clone(), value.clone());
                }
                UpdateOp::SetIfAbsent { field, value } => {
                    let absent = fields.get(field).map(|v| v.is_null()).unwrap_or(true);
                    if absent {
                        fields.insert(field.clone(), value.clone());
                    }
                }
                UpdateOp::Unset { field } => {
                    fields.remove(field);
                }
                UpdateOp::Incr { field, by } => {
                    let before = fields.get(field).and_then(|v| v.as_f64()).unwrap_or(0.0);
                    fields.insert(field.clone(), Value::F64(before + by));
                }
                UpdateOp::AppendUnique { field, values } => {
                    let mut arr = match fields.get(field) {
                        Some(Value::Arr(a)) => a.clone(),
                        Some(other) => vec![other.clone()],
                        None => Vec::new(),
                    };
                    for v in values {
                        if !arr.contains(v) {
                            arr.push(v.clone());
                        }
                    }
                    fields.insert(field.clone(), Value::Arr(arr));
                }
                UpdateOp::RemoveValues { field, values } => {
                    if let Some(Value::Arr(a)) = fields.get(field) {
                        let kept: Vec<Value> =
                            a.iter().filter(|v| !values.contains(v)).cloned().collect();
                        fields.insert(field.clone(), Value::Arr(kept));
                    }
                }
                UpdateOp::Trim { field, max } => {
                    if let Some(Value::Arr(a)) = fields.get(field) {
                        let start = a.len().saturating_sub(*max);
                        let kept = a[start..].to_vec();
                        fields.insert(field.clone(), Value::Arr(kept));
                    }
                }
            }
        }
        state.pending.insert(id.clone(), Some(fields));
        Ok(())
    }

    fn delete_doc(&self, id: &DocId, if_version: Option<Version>) -> Result<()> {
        if if_version.is_some() {
            return Err(WagonError::BadRequest(
                "this sink keeps no versions, so it cannot honour if_version".into(),
            ));
        }
        {
            let mut log = self.log.lock();
            log.deleted.push(id.clone());

            log.calls += 1;
        }
        self.state.lock().pending.insert(id.clone(), None);
        Ok(())
    }

    fn delete_by_query(&self, _query: &Query, _now_ms: i64) -> Result<Vec<DocId>> {
        let mut log = self.log.lock();
        log.calls += 1;
        Ok(Vec::new())
    }

    fn commit(&self) -> Result<()> {
        self.log.lock().commits += 1;
        let mut state = self.state.lock();
        let pending = std::mem::take(&mut state.pending);
        for (id, fields) in pending {
            match fields {
                Some(f) => {
                    state.docs.insert(id, f);
                }
                None => {
                    state.docs.remove(&id);
                }
            }
        }
        Ok(())
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        self.commit()?;
        std::fs::create_dir_all(dir)?;
        let bytes = serde_json::to_vec(&self.state.lock().docs)
            .map_err(|e| WagonError::Internal(e.to_string()))?;
        std::fs::write(dir.join("docs.json"), bytes)?;
        Ok(())
    }
}

/// A [`DocStore`] with the full `if_version` semantics from `wagon-core`.
#[derive(Default)]
pub struct TestDocs {
    state: Mutex<BTreeMap<DocId, (Version, serde_json::Value)>>,
    puts: Mutex<usize>,
    deletes: Mutex<usize>,
}

impl TestDocs {
    pub fn puts(&self) -> usize {
        *self.puts.lock()
    }
    pub fn deletes(&self) -> usize {
        *self.deletes.lock()
    }
}

impl DocStore for TestDocs {
    fn get(&self, id: &DocId) -> Result<Option<(Version, serde_json::Value)>> {
        Ok(self.state.lock().get(id).cloned())
    }

    fn mget(&self, ids: &[DocId]) -> Result<Vec<Option<(Version, serde_json::Value)>>> {
        let state = self.state.lock();
        Ok(ids.iter().map(|id| state.get(id).cloned()).collect())
    }

    fn writing_at(&self, _: wagon_core::LogOffset) {}

    fn put(
        &self,
        id: &DocId,
        value: serde_json::Value,
        if_version: Option<Version>,
    ) -> Result<Version> {
        let mut state = self.state.lock();
        let current = state.get(id).map(|(v, _)| *v);
        match (if_version, current) {
            (Some(0), Some(actual)) => {
                return Err(WagonError::VersionConflict {
                    id: id.clone(),
                    expected: 0,
                    actual,
                })
            }
            (Some(0), None) => {}
            (Some(want), Some(actual)) if want != actual => {
                return Err(WagonError::VersionConflict {
                    id: id.clone(),
                    expected: want,
                    actual,
                })
            }
            (Some(want), None) if want != 0 => {
                return Err(WagonError::VersionConflict {
                    id: id.clone(),
                    expected: want,
                    actual: 0,
                })
            }
            _ => {}
        }
        let next = current.unwrap_or(0) + 1;
        state.insert(id.clone(), (next, value));
        *self.puts.lock() += 1;
        Ok(next)
    }

    fn delete(&self, id: &DocId) -> Result<bool> {
        *self.deletes.lock() += 1;
        Ok(self.state.lock().remove(id).is_some())
    }

    fn count(&self) -> usize {
        self.state.lock().len()
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let bytes = serde_json::to_vec(&*self.state.lock())
            .map_err(|e| WagonError::Internal(e.to_string()))?;
        std::fs::write(dir.join("docs.json"), bytes)?;
        Ok(())
    }

    fn restore(dir: &Path) -> Result<Self> {
        let path = dir.join("docs.json");
        let state: BTreeMap<DocId, (Version, serde_json::Value)> = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path)?)?
        } else {
            BTreeMap::new()
        };
        Ok(TestDocs {
            state: Mutex::new(state),
            puts: Mutex::new(0),
            deletes: Mutex::new(0),
        })
    }
}
