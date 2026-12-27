//! In-memory counter and document stores.
//!
//! These implement `wagon_core::store::CounterStore` and `DocStore`, the same
//! traits `wagon-counters::MemCounterStore` and `wagon-docstore::MemDocStore`
//! implement, so swapping them in is a type substitution in
//! [`crate::mem::IndexState`] and nothing else.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use wagon_core::event::CounterOp;
use wagon_core::store::{CounterStore, CounterView, DocStore};
use wagon_core::{DocId, Result, Value, Version, WagonError};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CounterVal {
    Num(f64),
    Set(Vec<i64>),
}

impl From<&CounterVal> for Value {
    fn from(c: &CounterVal) -> Value {
        match c {
            CounterVal::Num(n) => Value::F64(*n),
            CounterVal::Set(s) => Value::Arr(s.iter().map(|v| Value::I64(*v)).collect()),
        }
    }
}

type CounterMap = BTreeMap<DocId, BTreeMap<String, CounterVal>>;

/// `id -> {name -> number | set}`, mutated in place. A counter bump never
/// reindexes a document: that is the whole point of the store.
#[derive(Debug, Default)]
pub struct MemCounters {
    inner: RwLock<CounterMap>,
}

impl MemCounters {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.inner.read().expect("counters lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn all(&self) -> CounterMap {
        self.inner.read().expect("counters lock").clone()
    }

    pub fn load(&self, map: CounterMap) {
        *self.inner.write().expect("counters lock") = map;
    }
}

fn apply_op(slot: &mut BTreeMap<String, CounterVal>, op: &CounterOp) {
    match op {
        CounterOp::Set { name, value } => {
            slot.insert(name.clone(), CounterVal::Num(*value));
        }
        CounterOp::Incr { name, by } => {
            let cur = match slot.get(name) {
                Some(CounterVal::Num(n)) => *n,
                _ => 0.0,
            };
            slot.insert(name.clone(), CounterVal::Num(cur + by));
        }
        CounterOp::AddToSet { name, values } => {
            let entry = slot
                .entry(name.clone())
                .or_insert_with(|| CounterVal::Set(Vec::new()));
            if !matches!(entry, CounterVal::Set(_)) {
                *entry = CounterVal::Set(Vec::new());
            }
            if let CounterVal::Set(s) = entry {
                for v in values {
                    if !s.contains(v) {
                        s.push(*v);
                    }
                }
            }
        }
        CounterOp::RemoveFromSet { name, values } => {
            if let Some(CounterVal::Set(s)) = slot.get_mut(name) {
                s.retain(|v| !values.contains(v));
            }
        }
        CounterOp::TrimSet { name, max } => {
            if let Some(CounterVal::Set(s)) = slot.get_mut(name) {
                if s.len() > *max {
                    let drop = s.len() - *max;
                    s.drain(0..drop);
                }
            }
        }
    }
}

impl CounterStore for MemCounters {
    fn apply(&self, id: &DocId, ops: &[CounterOp]) -> Result<()> {
        let mut g = self.inner.write().expect("counters lock");
        let slot = g.entry(id.clone()).or_default();
        for op in ops {
            apply_op(slot, op);
        }
        Ok(())
    }

    fn get(&self, id: &DocId, name: &str) -> Value {
        self.inner
            .read()
            .expect("counters lock")
            .get(id)
            .and_then(|m| m.get(name))
            .map(Value::from)
            .unwrap_or(Value::Null)
    }

    fn has(&self, id: &DocId) -> bool {
        self.inner.read().expect("counters lock").contains_key(id)
    }

    fn all_for(&self, id: &DocId) -> BTreeMap<String, Value> {
        // No schema here, so "every declared counter" is every counter this
        // document has. `MemEngine` lays the index's declared defaults under
        // this, which is what makes the two engines agree.
        self.inner
            .read()
            .expect("counters lock")
            .get(id)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), Value::from(v))).collect())
            .unwrap_or_default()
    }

    fn remove(&self, id: &DocId) -> Result<()> {
        self.inner.write().expect("counters lock").remove(id);
        Ok(())
    }

    fn snapshot_view(&self) -> Box<dyn CounterView> {
        Box::new(FrozenCounters {
            map: self.inner.read().expect("counters lock").clone(),
        })
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let bytes = serde_json::to_vec(&*self.inner.read().expect("counters lock"))
            .map_err(|e| WagonError::Storage(e.to_string()))?;
        std::fs::write(dir.join("counters.json"), bytes)?;
        Ok(())
    }

    fn restore(dir: &Path) -> Result<Self> {
        let path = dir.join("counters.json");
        if !path.exists() {
            return Ok(MemCounters::new());
        }
        let bytes = std::fs::read(&path)?;
        let map: CounterMap =
            serde_json::from_slice(&bytes).map_err(|e| WagonError::Storage(e.to_string()))?;
        Ok(MemCounters {
            inner: RwLock::new(map),
        })
    }
}

pub struct FrozenCounters {
    map: CounterMap,
}

impl CounterView for FrozenCounters {
    fn get(&self, id: &DocId, name: &str) -> Value {
        self.map
            .get(id)
            .and_then(|m| m.get(name))
            .map(Value::from)
            .unwrap_or(Value::Null)
    }
}

type DocMap = BTreeMap<DocId, (Version, serde_json::Value)>;

/// Versioned records served from a map: reads are immediately consistent and
/// never touch the index.
#[derive(Debug, Default)]
pub struct MemDocs {
    inner: RwLock<DocMap>,
    /// Counted for parity with the tantivy engine's store, so a stats
    /// response has the same shape whichever engine answered it.
    ///
    /// This store is never a cache -- it has no cap and holds every
    /// document -- so a miss here always means the document does not
    /// exist, never that it was evicted.
    hits: AtomicU64,
    misses: AtomicU64,
}

impl MemDocs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads answered from the map, and reads that found nothing.
    pub fn hit_miss(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    fn record(&self, found: bool) {
        if found {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn all(&self) -> DocMap {
        self.inner.read().expect("docs lock").clone()
    }

    pub fn load(&self, map: DocMap) {
        *self.inner.write().expect("docs lock") = map;
    }
}

impl DocStore for MemDocs {
    fn get(&self, id: &DocId) -> Result<Option<(Version, serde_json::Value)>> {
        let out = self.inner.read().expect("docs lock").get(id).cloned();
        self.record(out.is_some());
        Ok(out)
    }

    fn mget(&self, ids: &[DocId]) -> Result<Vec<Option<(Version, serde_json::Value)>>> {
        let g = self.inner.read().expect("docs lock");
        let out: Vec<_> = ids.iter().map(|id| g.get(id).cloned()).collect();
        for item in &out {
            self.record(item.is_some());
        }
        Ok(out)
    }

    fn put(
        &self,
        id: &DocId,
        value: serde_json::Value,
        if_version: Option<Version>,
    ) -> Result<Version> {
        let mut g = self.inner.write().expect("docs lock");
        let current = g.get(id).map(|(v, _)| *v);
        match (if_version, current) {
            (None, _) => {}
            (Some(0), None) => {}
            (Some(0), Some(_)) => return Err(WagonError::AlreadyExists(id.clone())),
            (Some(want), Some(have)) if want == have => {}
            (Some(want), have) => {
                return Err(WagonError::VersionConflict {
                    id: id.clone(),
                    expected: want,
                    actual: have.unwrap_or(0),
                })
            }
        }
        let next = current.unwrap_or(0) + 1;
        g.insert(id.clone(), (next, value));
        Ok(next)
    }

    fn delete(&self, id: &DocId) -> Result<bool> {
        Ok(self.inner.write().expect("docs lock").remove(id).is_some())
    }

    fn count(&self) -> usize {
        self.inner.read().expect("docs lock").len()
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let bytes = serde_json::to_vec(&*self.inner.read().expect("docs lock"))
            .map_err(|e| WagonError::Storage(e.to_string()))?;
        std::fs::write(dir.join("docs.json"), bytes)?;
        Ok(())
    }

    fn restore(dir: &Path) -> Result<Self> {
        let path = dir.join("docs.json");
        if !path.exists() {
            return Ok(MemDocs::new());
        }
        let bytes = std::fs::read(&path)?;
        let map: DocMap =
            serde_json::from_slice(&bytes).map_err(|e| WagonError::Storage(e.to_string()))?;
        Ok(MemDocs {
            inner: RwLock::new(map),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_incr_and_set() {
        let c = MemCounters::new();
        let id = "a".to_string();
        c.apply(
            &id,
            &[CounterOp::Incr {
                name: "likes".into(),
                by: 2.0,
            }],
        )
        .unwrap();
        c.apply(
            &id,
            &[CounterOp::Incr {
                name: "likes".into(),
                by: 3.0,
            }],
        )
        .unwrap();
        assert_eq!(c.get(&id, "likes"), Value::F64(5.0));
        assert_eq!(c.get(&id, "nope"), Value::Null);
    }

    #[test]
    fn counter_sets_are_unique_and_trimmed() {
        let c = MemCounters::new();
        let id = "a".to_string();
        c.apply(
            &id,
            &[
                CounterOp::AddToSet {
                    name: "seen".into(),
                    values: vec![1, 2, 2, 3],
                },
                CounterOp::TrimSet {
                    name: "seen".into(),
                    max: 2,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            c.get(&id, "seen"),
            Value::Arr(vec![Value::I64(2), Value::I64(3)])
        );
    }

    #[test]
    fn doc_store_cas() {
        let d = MemDocs::new();
        let id = "x".to_string();
        assert_eq!(d.put(&id, serde_json::json!({"a":1}), Some(0)).unwrap(), 1);
        assert!(matches!(
            d.put(&id, serde_json::json!({"a":2}), Some(0)),
            Err(WagonError::AlreadyExists(_))
        ));
        assert!(matches!(
            d.put(&id, serde_json::json!({"a":2}), Some(7)),
            Err(WagonError::VersionConflict { .. })
        ));
        assert_eq!(d.put(&id, serde_json::json!({"a":2}), Some(1)).unwrap(), 2);
    }
}
