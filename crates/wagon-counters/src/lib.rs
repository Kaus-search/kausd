//! In-place counter store for fast-changing numbers and small sets.
//!
//! This crate carries the engine's central performance idea (SPEC non-negotiable 3):
//! a like, a view or a share mutates a number **in place** and never causes a
//! document reindex. The store is read once per candidate document inside the
//! scoring loop, so the read path is built to be cheap and, for numeric counters,
//! allocation-free.
//!
//! # Layout
//!
//! ```text
//! MemCounterStore
//!   schema:  CounterDef list + name -> slot index map   (built once, immutable)
//!   shards:  [ RwLock<HashMap<Arc<str>, Arc<Row>>> ; 64 ]
//!   Row:     Vec<Slot>, one slot per declared counter, indexed by slot number
//! ```
//!
//! ## Why shard
//!
//! Counter writes are the highest-frequency mutation in the engine and they arrive
//! from many documents at once. A single `RwLock<HashMap<..>>` would serialise every
//! writer behind one exclusive lock even though they touch unrelated documents.
//! The keyspace is split into [`SHARDS`] independent maps, each behind its own
//! `parking_lot::RwLock`, so two writers collide only when their ids hash to the
//! same shard. 64 shards is the usual sweet spot: enough that contention is rare at
//! realistic core counts, small enough that a cross-shard operation (`count`,
//! snapshot, persist) is still a short loop.
//!
//! The shard index comes from the **high** bits of the ahash of the id while the
//! per-shard `HashMap` consumes the low bits for its bucket index; taking both from
//! the same end would put every key in a shard into the same bucket neighbourhood.
//! The hasher is seeded with fixed constants so shard placement is deterministic
//! across runs and across a persist/restore cycle.
//!
//! ## Why slots, not string keys
//!
//! A document's counters are a small fixed record, one slot per `CounterDef`, typed
//! by its `CounterType`. The `name -> slot` map is built **once** at construction
//! from the schema. A read hashes the name once against that small global map and
//! then indexes the row by integer; it never hashes a string against a per-document
//! map. Hot loops should hoist even that: resolve the name with
//! [`MemCounterStore::slot_of`] (or [`CounterSnapshot::slot_of`]) outside the loop
//! and call `get_slot` per document, which is a pointer chase plus an array index.
//!
//! ## Snapshot design, and what it costs
//!
//! [`CounterStore::snapshot_view`] must give a query a consistent point-in-time read
//! while writes continue. The design here is **copy-on-write rows plus a cached,
//! coalescing snapshot**:
//!
//! * Rows are stored as `Arc<Row>` and mutated through `Arc::make_mut`. With no
//!   snapshot outstanding the refcount is 1 and the mutation happens in place with
//!   zero allocation - the hot write path is unchanged. If a snapshot is holding the
//!   row, the first write after that clones **just that row**, leaving the snapshot's
//!   copy frozen.
//! * Building a snapshot therefore clones the 64 `HashMap`s but *not* their contents:
//!   keys are `Arc<str>` and values are `Arc<Row>`, so the copy is O(rows) pointer
//!   writes and refcount bumps, not a deep copy of every set.
//! * The result is cached in an `arc_swap::ArcSwap` and tagged with the write
//!   generation it was built at. A snapshot taken when nothing has been written since
//!   the last one is an `Arc` clone and an atomic load - free. Rebuilds are serialised
//!   by a mutex so a burst of concurrent queries pays for at most one rebuild.
//!
//! Honest cost: under a continuous write stream every query pays an O(number of
//! documents with counters) shallow copy - roughly 16 bytes and two atomic increments
//! per document - plus the allocation of 64 hash tables. At a million counter-bearing
//! documents that is a few milliseconds and tens of megabytes of transient table, so
//! a query-per-write workload would hurt; a real deployment amortises it because many
//! queries land between writes, and a caller that wants a bounded rebuild rate can
//! take one view per commit interval (SPEC: 1000ms) and reuse it. The rebuild takes a
//! read lock on every shard at once, which excludes *writers* (not other readers) for
//! the duration of the copy; that is what makes the view a true cross-shard
//! point-in-time read rather than a smear. Rebuilds are serialised by the rebuild
//! mutex, which is also what keeps the all-shards lock acquisition deadlock-free.
//!
//! The alternative - a persistent/immutable map (HAMT) with structural sharing - would
//! make snapshots O(1) at the cost of a slower, allocating write path. Counter writes
//! are the thing this engine exists to make cheap, so the trade was made the other way.
//!
//! ## Value semantics
//!
//! [`CounterStore::get`] returns, in order:
//!
//! 1. `Value::Null` if the counter name is not declared in the schema, or the
//!    document has no row at all (nothing has ever been written for that id).
//! 2. The stored value: `Value::I64` / `Value::F64` / `Value::Arr` of `Value::I64`.
//! 3. For a declared-but-never-written slot on an existing row, the `CounterDef`
//!    default (typed to the counter's type), or `Value::Null` when there is none.
//!    An `I64Set` slot with nothing in it reads as an empty array, never null: the
//!    row exists and the set is simply empty.

use ahash::RandomState;
use arc_swap::ArcSwap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use wagon_core::error::{Result, WagonError};
use wagon_core::event::CounterOp;
use wagon_core::schema::{CounterDef, CounterType, IndexSchema};
use wagon_core::store::{CounterStore, CounterView};
use wagon_core::value::Value;
use wagon_core::DocId;

/// Number of independent lock-protected maps the keyspace is split into.
pub const SHARDS: usize = 64;

/// File written by [`CounterStore::persist`] inside the given directory.
pub const COUNTERS_FILE: &str = "counters.bin";

/// Bumped when the on-disk layout changes incompatibly.
const FORMAT_VERSION: u32 = 1;

/// Fixed hasher seeds: shard placement must not vary run to run.
const SEEDS: [u64; 4] = [
    0x243f_6a88_85a3_08d3,
    0x1319_8a2e_0370_7344,
    0xa409_3822_299f_31d0,
    0x082e_fa98_ec4e_6c89,
];

fn hash_state() -> RandomState {
    RandomState::with_seeds(SEEDS[0], SEEDS[1], SEEDS[2], SEEDS[3])
}

type Shard = HashMap<Arc<str>, Arc<Row>, RandomState>;

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// One document's counters: a fixed record, one slot per declared counter.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Row {
    slots: Vec<Slot>,
}

impl Row {
    fn with_len(n: usize) -> Self {
        Row {
            slots: vec![Slot::Unset; n],
        }
    }
}

/// A single counter cell, typed per `CounterType`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Slot {
    /// Declared but never written: reads fall back to the schema default.
    Unset,
    I64(i64),
    F64(f64),
    /// Insertion-ordered; `TrimSet` drops from the front, so oldest first.
    Set(Vec<i64>),
}

fn set_mut(slot: &mut Slot) -> &mut Vec<i64> {
    if !matches!(slot, Slot::Set(_)) {
        *slot = Slot::Set(Vec::new());
    }
    match slot {
        Slot::Set(s) => s,
        _ => unreachable!("just set to Slot::Set"),
    }
}

// ---------------------------------------------------------------------------
// Schema side table
// ---------------------------------------------------------------------------

/// Counter definitions plus the `name -> slot` map, built once and never mutated.
#[derive(Debug)]
struct CounterSchema {
    defs: Vec<CounterDef>,
    by_name: HashMap<String, usize, RandomState>,
}

impl CounterSchema {
    fn build(defs: Vec<CounterDef>) -> Result<Self> {
        let mut by_name: HashMap<String, usize, RandomState> =
            HashMap::with_capacity_and_hasher(defs.len(), hash_state());
        for (i, d) in defs.iter().enumerate() {
            if by_name.insert(d.name.clone(), i).is_some() {
                return Err(WagonError::Schema(format!("duplicate counter: {}", d.name)));
            }
        }
        Ok(CounterSchema { defs, by_name })
    }

    #[inline]
    fn slot(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }
}

/// Resolve a slot (or its absence) to a `Value`, applying the schema default.
#[inline]
fn resolve(def: &CounterDef, slot: Option<&Slot>) -> Value {
    match slot {
        Some(Slot::I64(v)) => Value::I64(*v),
        Some(Slot::F64(v)) => Value::F64(*v),
        Some(Slot::Set(s)) => Value::Arr(s.iter().map(|v| Value::I64(*v)).collect()),
        Some(Slot::Unset) | None => default_value(def),
    }
}

#[inline]
fn default_value(def: &CounterDef) -> Value {
    match (def.ctype, def.default) {
        (CounterType::I64Set, _) => Value::Arr(Vec::new()),
        (_, None) => Value::Null,
        (CounterType::I64, Some(d)) => Value::I64(d as i64),
        (CounterType::F64, Some(d)) => Value::F64(d),
    }
}

/// Reject an op that does not match the counter's declared type. Wagon has no
/// dynamic mapping, so a mismatch is a client error, not a coercion.
fn check_op(def: &CounterDef, op: &CounterOp) -> Result<()> {
    let is_set = def.ctype == CounterType::I64Set;
    let (op_name, wants_set) = match op {
        CounterOp::Set { .. } => ("set", false),
        CounterOp::Incr { .. } => ("incr", false),
        CounterOp::AddToSet { .. } => ("add_to_set", true),
        CounterOp::RemoveFromSet { .. } => ("remove_from_set", true),
        CounterOp::TrimSet { .. } => ("trim_set", true),
    };
    if is_set == wants_set {
        return Ok(());
    }
    Err(WagonError::BadRequest(format!(
        "counter '{}' is declared {:?}; op '{}' does not apply to it",
        def.name, def.ctype, op_name
    )))
}

fn op_name(op: &CounterOp) -> &str {
    match op {
        CounterOp::Set { name, .. }
        | CounterOp::Incr { name, .. }
        | CounterOp::AddToSet { name, .. }
        | CounterOp::RemoveFromSet { name, .. }
        | CounterOp::TrimSet { name, .. } => name,
    }
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Sharded in-memory counter store.
///
/// See the crate docs for the sharding, slot and snapshot design.
#[derive(Debug)]
pub struct MemCounterStore {
    schema: Arc<CounterSchema>,
    shards: Box<[RwLock<Shard>]>,
    hash: RandomState,
    /// Incremented under a shard write lock on every mutation. A cached snapshot
    /// tagged with the current generation is known to be up to date.
    generation: AtomicU64,
    cached: ArcSwap<SnapshotInner>,
    /// Serialises snapshot rebuilds: dedupes concurrent builders, and keeps the
    /// all-shards read-lock acquisition free of deadlock.
    rebuild: Mutex<()>,
}

impl MemCounterStore {
    /// Build an empty store for the given counter definitions. The slot order is
    /// the definition order and is fixed for the life of the store.
    pub fn new(defs: Vec<CounterDef>) -> Result<Self> {
        let schema = Arc::new(CounterSchema::build(defs)?);
        let hash = hash_state();
        let shards: Box<[RwLock<Shard>]> = (0..SHARDS)
            .map(|_| RwLock::new(Shard::with_hasher(hash.clone())))
            .collect();
        let empty = SnapshotInner::empty(schema.clone(), hash.clone());
        Ok(MemCounterStore {
            schema,
            shards,
            hash,
            // The cached snapshot starts at generation 0 and writes start at 1,
            // so the first real snapshot always rebuilds.
            generation: AtomicU64::new(1),
            cached: ArcSwap::from(Arc::new(empty)),
            rebuild: Mutex::new(()),
        })
    }

    /// Build from an index schema's `counters` section.
    pub fn from_schema(schema: &IndexSchema) -> Result<Self> {
        Self::new(schema.counters.clone())
    }

    /// The counter definitions, in slot order.
    pub fn defs(&self) -> &[CounterDef] {
        &self.schema.defs
    }

    /// Resolve a counter name to its slot index once, outside a hot loop.
    #[inline]
    pub fn slot_of(&self, name: &str) -> Option<usize> {
        self.schema.slot(name)
    }

    /// Read a counter by slot index. A document with no row reads as the
    /// counter's declared default, exactly as a row whose slot was never
    /// written does: whether a document has been bumped yet is an internal
    /// storage detail and must not change what a ranking expression sees.
    /// `Value::Null` only for an unknown slot.
    #[inline]
    pub fn get_slot(&self, id: &DocId, slot: usize) -> Value {
        let Some(def) = self.schema.defs.get(slot) else {
            return Value::Null;
        };
        let guard = self.shards[self.shard_of(id)].read();
        match guard.get(id.as_str()) {
            Some(row) => resolve(def, row.slots.get(slot)),
            None => resolve(def, None),
        }
    }

    /// Number of documents holding a counter row.
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.shards.iter().all(|s| s.read().is_empty())
    }

    /// A consistent point-in-time view. Cheap when nothing has been written since
    /// the last call; see the crate docs for the cost when it has.
    pub fn snapshot(&self) -> CounterSnapshot {
        let cached = self.cached.load_full();
        if cached.generation == self.generation.load(Ordering::Acquire) {
            return CounterSnapshot(cached);
        }
        let _build = self.rebuild.lock();
        // Another thread may have rebuilt while we waited for the mutex.
        let cached = self.cached.load_full();
        if cached.generation == self.generation.load(Ordering::Acquire) {
            return CounterSnapshot(cached);
        }
        // Hold every shard read lock at once so no writer can land mid-copy: this
        // is what makes the view a point in time rather than a smear across shards.
        let guards: Vec<_> = self.shards.iter().map(|s| s.read()).collect();
        let generation = self.generation.load(Ordering::Acquire);
        let shards: Vec<Shard> = guards.iter().map(|g| (**g).clone()).collect();
        drop(guards);
        let snap = Arc::new(SnapshotInner {
            generation,
            schema: self.schema.clone(),
            hash: self.hash.clone(),
            shards: shards.into_boxed_slice(),
        });
        self.cached.store(snap.clone());
        tracing::debug!(generation, rows = snap.len(), "counter snapshot rebuilt");
        CounterSnapshot(snap)
    }

    #[inline]
    fn shard_of(&self, id: &str) -> usize {
        shard_of(&self.hash, id)
    }
}

/// Shard index from the *high* bits of the hash; the per-shard map uses the low
/// bits for its buckets.
#[inline]
fn shard_of(state: &RandomState, id: &str) -> usize {
    let mut h = state.build_hasher();
    h.write(id.as_bytes());
    (h.finish() >> 56) as usize % SHARDS
}

impl CounterStore for MemCounterStore {
    fn apply(&self, id: &DocId, ops: &[CounterOp]) -> Result<()> {
        // Validate every op before touching the row, so a bad batch leaves no
        // half-applied state behind.
        for op in ops {
            let name = op_name(op);
            let slot = self
                .schema
                .slot(name)
                .ok_or_else(|| WagonError::BadRequest(format!("unknown counter: {name}")))?;
            check_op(&self.schema.defs[slot], op)?;
        }
        if ops.is_empty() {
            return Ok(());
        }

        let width = self.schema.defs.len();
        let mut guard = self.shards[self.shard_of(id)].write();
        if !guard.contains_key(id.as_str()) {
            guard.insert(Arc::from(id.as_str()), Arc::new(Row::with_len(width)));
        }
        let row_arc = guard.get_mut(id.as_str()).expect("row just inserted");
        // Copy-on-write: in place while no snapshot holds this row, otherwise one
        // clone of this row alone.
        let row = Arc::make_mut(row_arc);
        if row.slots.len() < width {
            row.slots.resize(width, Slot::Unset);
        }

        for op in ops {
            let i = self.schema.slot(op_name(op)).expect("validated above");
            let def = &self.schema.defs[i];
            let slot = &mut row.slots[i];
            match op {
                CounterOp::Set { value, .. } => {
                    *slot = match def.ctype {
                        CounterType::I64 => Slot::I64(*value as i64),
                        CounterType::F64 => Slot::F64(*value),
                        CounterType::I64Set => unreachable!("validated above"),
                    };
                }
                CounterOp::Incr { by, .. } => {
                    *slot = match def.ctype {
                        CounterType::I64 => {
                            let cur = match slot {
                                Slot::I64(v) => *v,
                                _ => def.default.map(|d| d as i64).unwrap_or(0),
                            };
                            Slot::I64(cur.saturating_add(*by as i64))
                        }
                        CounterType::F64 => {
                            let cur = match slot {
                                Slot::F64(v) => *v,
                                _ => def.default.unwrap_or(0.0),
                            };
                            Slot::F64(cur + *by)
                        }
                        CounterType::I64Set => unreachable!("validated above"),
                    };
                }
                CounterOp::AddToSet { values, .. } => {
                    let set = set_mut(slot);
                    for v in values {
                        if !set.contains(v) {
                            set.push(*v);
                        }
                    }
                }
                CounterOp::RemoveFromSet { values, .. } => {
                    let set = set_mut(slot);
                    set.retain(|v| !values.contains(v));
                }
                CounterOp::TrimSet { max, .. } => {
                    let set = set_mut(slot);
                    if set.len() > *max {
                        // Insertion order is preserved, so the front is oldest.
                        set.drain(..set.len() - *max);
                    }
                }
            }
        }
        // Bump while still holding the lock: a snapshot that excludes writers and
        // then reads the generation can never miss a mutation it copied.
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    #[inline]
    fn get(&self, id: &DocId, name: &str) -> Value {
        let Some(slot) = self.schema.slot(name) else {
            return Value::Null;
        };
        let def = &self.schema.defs[slot];
        let guard = self.shards[self.shard_of(id)].read();
        match guard.get(id.as_str()) {
            Some(row) => resolve(def, row.slots.get(slot)),
            None => resolve(def, None),
        }
    }

    #[inline]
    fn has(&self, id: &DocId) -> bool {
        self.shards[self.shard_of(id)]
            .read()
            .contains_key(id.as_str())
    }

    fn all_for(&self, id: &DocId) -> std::collections::BTreeMap<String, Value> {
        // One lock for the whole record rather than one per counter: a caller
        // reading a document's counters is asking what they are *together*,
        // and taking the lock once is also the only way the answer is a
        // consistent one rather than a smear across concurrent writes.
        let guard = self.shards[self.shard_of(id)].read();
        let row = guard.get(id.as_str());
        self.schema
            .defs
            .iter()
            .enumerate()
            .map(|(slot, def)| {
                let value = match row {
                    Some(row) => resolve(def, row.slots.get(slot)),
                    None => resolve(def, None),
                };
                (def.name.clone(), value)
            })
            .collect()
    }

    fn remove(&self, id: &DocId) -> Result<()> {
        let mut guard = self.shards[self.shard_of(id)].write();
        if guard.remove(id.as_str()).is_some() {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    fn snapshot_view(&self) -> Box<dyn CounterView> {
        Box::new(self.snapshot())
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        // Persist from a snapshot so the file is a consistent point in time even
        // if writes continue underneath.
        let snap = self.snapshot();
        let mut rows: Vec<(&str, &Row)> = Vec::with_capacity(snap.0.len());
        for shard in snap.0.shards.iter() {
            for (k, v) in shard.iter() {
                rows.push((&**k, &**v));
            }
        }
        // Deterministic bytes for the same logical state.
        rows.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let payload = PersistedRef {
            format: FORMAT_VERSION,
            counters: &self.schema.defs,
            rows,
        };

        let tmp = dir.join(format!("{COUNTERS_FILE}.tmp"));
        let final_path = dir.join(COUNTERS_FILE);
        {
            let file = std::fs::File::create(&tmp)?;
            let mut w = BufWriter::new(file);
            bincode::serialize_into(&mut w, &payload)
                .map_err(|e| WagonError::Storage(format!("counters encode: {e}")))?;
            use std::io::Write;
            w.flush()?;
        }
        std::fs::rename(&tmp, &final_path)?;
        tracing::debug!(rows = snap.len(), dir = %dir.display(), "counters persisted");
        Ok(())
    }

    fn restore(dir: &Path) -> Result<Self> {
        let path = dir.join(COUNTERS_FILE);
        let file = std::fs::File::open(&path)
            .map_err(|e| WagonError::Storage(format!("counters open {}: {e}", path.display())))?;
        let payload: PersistedOwned = bincode::deserialize_from(BufReader::new(file))
            .map_err(|e| WagonError::Storage(format!("counters decode: {e}")))?;
        if payload.format != FORMAT_VERSION {
            return Err(WagonError::Storage(format!(
                "counters: unsupported format {} (expected {FORMAT_VERSION})",
                payload.format
            )));
        }
        let store = MemCounterStore::new(payload.counters)?;
        for (id, row) in payload.rows {
            let shard = store.shard_of(&id);
            store.shards[shard]
                .write()
                .insert(Arc::from(id.as_str()), Arc::new(row));
        }
        store.generation.fetch_add(1, Ordering::AcqRel);
        tracing::debug!(rows = store.len(), dir = %dir.display(), "counters restored");
        Ok(store)
    }
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct SnapshotInner {
    generation: u64,
    schema: Arc<CounterSchema>,
    hash: RandomState,
    shards: Box<[Shard]>,
}

impl SnapshotInner {
    fn empty(schema: Arc<CounterSchema>, hash: RandomState) -> Self {
        let shards: Box<[Shard]> = (0..SHARDS)
            .map(|_| Shard::with_hasher(hash.clone()))
            .collect();
        SnapshotInner {
            generation: 0,
            schema,
            hash,
            shards,
        }
    }

    fn len(&self) -> usize {
        self.shards.iter().map(|s| s.len()).sum()
    }
}

/// A frozen, lock-free read view of the counter store.
///
/// Cloning is an `Arc` bump. Reads take no lock and, for numeric counters, make no
/// allocation; a set read allocates the returned array.
#[derive(Debug, Clone)]
pub struct CounterSnapshot(Arc<SnapshotInner>);

impl CounterSnapshot {
    /// Resolve a counter name to its slot index once, outside a hot loop.
    #[inline]
    pub fn slot_of(&self, name: &str) -> Option<usize> {
        self.0.schema.slot(name)
    }

    /// Read by slot index: a hash of the id, a pointer chase and an array index.
    #[inline]
    pub fn get_slot(&self, id: &DocId, slot: usize) -> Value {
        let Some(def) = self.0.schema.defs.get(slot) else {
            return Value::Null;
        };
        let shard = &self.0.shards[shard_of(&self.0.hash, id)];
        match shard.get(id.as_str()) {
            Some(row) => resolve(def, row.slots.get(slot)),
            None => resolve(def, None),
        }
    }

    /// Documents in the view.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.shards.iter().all(|s| s.is_empty())
    }
}

impl CounterView for CounterSnapshot {
    #[inline]
    fn get(&self, id: &DocId, name: &str) -> Value {
        match self.0.schema.slot(name) {
            Some(slot) => self.get_slot(id, slot),
            None => Value::Null,
        }
    }
}

// ---------------------------------------------------------------------------
// Persistence payloads
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct PersistedRef<'a> {
    format: u32,
    counters: &'a [CounterDef],
    rows: Vec<(&'a str, &'a Row)>,
}

#[derive(Deserialize)]
struct PersistedOwned {
    format: u32,
    counters: Vec<CounterDef>,
    rows: Vec<(String, Row)>,
}

#[cfg(test)]
mod tests;
