//! Versioned document store with compare-and-set and immediate reads.
//!
//! Capability target W3: get/mget, upsert, create-if-absent, compare-and-set on a
//! version, read-your-writes. This store exists *separately from the index* for one
//! reason: the Tantivy index only shows a write after the next commit (1000ms by
//! default), while a key-value reader must see its own write immediately. Reads here
//! are served straight from the map under a shard read lock, so a `put` that has
//! returned is visible to the next `get`, with no commit in between.
//!
//! # Layout
//!
//! ```text
//! MemDocStore
//!   shards: [ RwLock<HashMap<Arc<str>, Record>> ; 64 ]
//!   Record: { version: Version, json: Box<[u8]> }
//! ```
//!
//! # Why bodies are compressed against a trained dictionary
//!
//! These documents are small and alike: every one repeats the same field names,
//! and often the same handful of values. zstd alone barely dents a 350-byte
//! payload, because it has no room to build a model before the input ends. A
//! dictionary trained on the corpus gives it that model up front, and the same
//! payload falls to about 67 bytes -- near 5x. With the map's own overhead that
//! is 149 bytes a document against 652 held plain, measured by the `memcost`
//! example.
//!
//! The dictionary is trained once, from the first [`DICT_SAMPLES`] bodies
//! written. Until then bodies are held plain and kept as samples; when the
//! sample is full the dictionary is built and every body held so far is
//! recompressed. Each record remembers which of the two it is, so a write
//! racing with training is never misread.
//!
//! # Why the source is held as bytes, not as a parsed `Value`
//!
//! A document is kept as the JSON text it arrived as, and parsed on the way out.
//! `serde_json::Value` is a tree: every field name is its own `String` allocation
//! and every value its own node, so its cost scales with a document's *field
//! count* rather than its size. Measured on documents of ~19 small fields, a
//! `Value` costs about 2.7 KB against 410 bytes of source -- 8.4x -- while the
//! same source held as bytes costs about 599 bytes, or 1.9x. At tens of millions
//! of documents that difference is the difference between a machine that exists
//! and one that does not.
//!
//! The trade is a parse per read. For a search page hydrating a few tens of hits
//! that is microseconds, and it is paid only on documents actually returned,
//! whereas the tree was paid for every document held.
//!
//! Sharded exactly like `wagon-counters`: one `parking_lot::RwLock` per shard so
//! writers to unrelated ids never queue behind each other, with the shard index
//! taken from the **high** bits of a fixed-seed ahash of the id while the per-shard
//! `HashMap` uses the low bits for its buckets.
//!
//! # Versions and the compare-and-set contract
//!
//! Every successful write increments the document's version; the first write of a
//! document returns version 1. Version 0 is never a stored version - it means
//! "absent", which is what makes `if_version: Some(0)` read naturally as
//! "create only".
//!
//! | `if_version` | Meaning | Failure |
//! |---|---|---|
//! | `None` | upsert | - |
//! | `Some(0)` | the document must be absent | [`WagonError::AlreadyExists`] |
//! | `Some(v)` | the current version must equal `v` | [`WagonError::VersionConflict`] |
//!
//! A compare-and-set against a document that does not exist is reported as
//! `VersionConflict { expected: v, actual: 0 }`, using 0 for "absent" rather than a
//! separate not-found error, so a caller retrying a CAS loop has one case to handle.
//!
//! The whole compare-and-swap happens under the shard's write lock, so concurrent
//! CAS attempts against the same version cannot both win. SPEC non-negotiable 4
//! means the engine's own writer is single-threaded anyway; this store is still safe
//! for the API layer to call directly.

use ahash::RandomState;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, BufWriter};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use wagon_core::error::{Result, WagonError};
use wagon_core::store::DocStore;
use wagon_core::{version, DocId, Version};

/// Number of independent lock-protected maps the keyspace is split into.
pub const SHARDS: usize = 64;

/// How far a shard may drift above its share of the cap before a batch of
/// evictions brings it back, as a divisor of that share: a sixteenth.
///
/// Picking the coldest records costs a scan of the shard. Paying that per
/// write turns the cap into a cliff; paying it once per batch spreads it over
/// the whole slice, which is what makes a bounded store cost about the same
/// per write as an unbounded one.
const EVICTION_SLACK_DIVISOR: usize = 16;

/// File written by [`DocStore::persist`] inside the given directory.
pub const DOCS_FILE: &str = "docstore.bin";

/// Bumped when the on-disk layout changes incompatibly.
const FORMAT_VERSION: u32 = 1;

/// zstd's default level. Higher levels buy little on this shape and cost time on
/// a path that holds the write lock.
const ZSTD_LEVEL: i32 = 3;

/// The zstd frame magic, which tells a compressed store from one written before
/// compression existed.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Fixed hasher seeds: shard placement must not vary run to run.
const SEEDS: [u64; 4] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
];

fn hash_state() -> RandomState {
    RandomState::with_seeds(SEEDS[0], SEEDS[1], SEEDS[2], SEEDS[3])
}

/// How many bodies are gathered before the dictionary is trained.
///
/// zstd's trainer wants a few thousand samples to find the structure; far more
/// than that buys little and delays the point where compression starts.
pub const DICT_SAMPLES: usize = 2000;

/// The dictionary's size. Small enough to be free at this scale -- one per
/// index -- and large enough to hold every field name and the common values.
pub const DICT_BYTES: usize = 64 * 1024;

/// zstd level for bodies. With a dictionary the gain above level 3 is slight
/// and the cost on the write path is not, and this runs on every indexed
/// document.
const BODY_LEVEL: i32 = 3;

/// Rewrite the body file when this much of it or less is still reachable.
const COMPACT_BELOW: f64 = 0.5;

/// ...but never for a file smaller than this. Rewriting takes every shard's
/// write lock, which is not worth doing to reclaim a few megabytes.
const COMPACT_FLOOR_BYTES: u64 = 64 * 1024 * 1024;

mod spill;

use spill::{Loc, Spill};

/// A stored body, which is either compressed against the dictionary or not.
///
/// Both forms exist at once only until training finishes, but the distinction
/// is kept per record rather than per store so that a write landing during
/// training cannot be read back with the wrong decoder.
#[derive(Debug, Clone)]
enum Body {
    /// JSON text as it arrived.
    Plain(Box<[u8]>),
    /// zstd frame, to be read back with the store's dictionary.
    Packed(Box<[u8]>),
    /// In the body file rather than the heap. `packed` says whether the bytes
    /// there are a zstd frame or JSON text, because a body can be spilled
    /// before the dictionary exists and is not rewritten when it arrives.
    Spilled { loc: Loc, packed: bool },
}

#[derive(Debug, Clone)]
struct Record {
    version: Version,
    body: Body,
    /// The commit generation this record was written in, and the clock the
    /// eviction rule reads.
    ///
    /// A record is evictable only once the index has committed past it,
    /// because until then the index cannot answer for it and dropping it
    /// would lose an acknowledged write. See [`MemDocStore::set_capacity`].
    written_at: u64,
    /// A counter bumped on every read, for the approximate LRU. Not a
    /// timestamp: a clock read per `get` would cost more than the eviction
    /// saves, and the only thing eviction needs is a usable ordering.
    ///
    /// Atomic so that a read can record itself under the shard's *read*
    /// lock. A `get` queueing behind writers to update an eviction hint
    /// would be a poor trade, and a hint that is slightly stale costs only a
    /// slightly worse choice of victim.
    touched: Arc<AtomicU64>,
}

impl Body {
    /// Bytes this body occupies **in memory**.
    ///
    /// A spilled body is on disk and counts as nothing here, which is the
    /// honest answer for a memory budget and the reason the figure is not
    /// simply the document's size: spilling is how a large body stops
    /// costing resident memory in the first place.
    fn heap_bytes(&self) -> u64 {
        match self {
            Body::Plain(b) | Body::Packed(b) => b.len() as u64,
            Body::Spilled { .. } => 0,
        }
    }
}

/// What one record costs beyond its body: the `Record` itself, the `Arc<str>`
/// id with its header, the `AtomicU64` behind another `Arc`, and the
/// `HashMap` bucket holding them.
///
/// An estimate, deliberately. The alternative is measuring the allocator,
/// which a store cannot do portably, and a budget that ignored per-record
/// overhead would be wrong by the largest factor exactly where it matters
/// most -- many small documents, which is the case that makes a record count
/// a bad proxy for memory in the first place.
const RECORD_OVERHEAD_BYTES: u64 = 96;

/// Parse a stored body back into a `Value`.
///
/// Only bytes that `serde_json` itself produced, or that were validated on the
/// way in, are ever stored, so a failure here means the store was corrupted in
/// memory rather than that a caller sent something bad.
#[inline]
fn parse(json: &[u8]) -> Result<serde_json::Value> {
    Ok(serde_json::from_slice(json)?)
}

/// A trained dictionary, prepared once for both directions.
///
/// Preparing is the expensive half of using a dictionary: zstd digests the
/// 64 KB into its own tables. Doing that per call would cost more than the
/// compression itself, so it is done once here and every call borrows it.
struct Prepared {
    /// The dictionary as trained, kept so a snapshot or a rebuild can reuse it.
    raw: Vec<u8>,
    encoder: zstd::dict::EncoderDictionary<'static>,
    decoder: zstd::dict::DecoderDictionary<'static>,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("bytes", &self.raw.len())
            .finish()
    }
}

impl Prepared {
    fn new(raw: Vec<u8>) -> Self {
        let encoder = zstd::dict::EncoderDictionary::copy(&raw, BODY_LEVEL);
        let decoder = zstd::dict::DecoderDictionary::copy(&raw);
        Prepared {
            raw,
            encoder,
            decoder,
        }
    }
}

/// The dictionary, and the samples gathered while there is not one yet.
#[derive(Debug)]
enum Dict {
    Training(Vec<Vec<u8>>),
    /// A writer has taken the samples and is building the dictionary. Bodies
    /// written now are held plain, which is always readable, and no second
    /// writer starts a second training: two dictionaries would make the first
    /// one's bodies undecodable.
    Building,
    Ready(Arc<Prepared>),
    /// Training was tried and failed, or the corpus was too uniform for zstd to
    /// build a dictionary from. Bodies stay plain; nothing else changes.
    Off,
}

type Shard = HashMap<Arc<str>, Record, RandomState>;

/// Sharded in-memory versioned document store.
#[derive(Debug)]
pub struct MemDocStore {
    shards: Box<[RwLock<Shard>]>,
    /// Most records to keep resident, or `None` for all of them.
    ///
    /// Unset, this store behaves exactly as it always has: every document
    /// that was written is in memory, and `get` never misses. See
    /// [`MemDocStore::set_capacity`] for what setting it changes and what
    /// the caller then owes.
    capacity: Option<usize>,
    /// A memory budget, in bytes, as an alternative to a record count.
    ///
    /// `--doc-cache-entries` bounds how many records are resident, so the
    /// memory it implies depends on how big they are -- which the person
    /// sizing the machine does not control and often does not know. This
    /// bounds the thing they actually have.
    capacity_bytes: Option<u64>,
    /// Resident reads, and reads the caller had to go to the index for.
    ///
    /// Only meaningful with a cap set: an uncapped store holds every
    /// document, so a `None` means the document does not exist rather than
    /// that it was evicted. Counted anyway, unconditionally, because a
    /// branch on `capacity` in the read path would cost more than the
    /// increment and the figures are simply ignored when unbounded.
    hits: AtomicU64,
    misses: AtomicU64,
    /// Resident bytes per shard, maintained under that shard's write lock.
    ///
    /// Kept rather than summed on demand: the scan this would replace is
    /// linear in the shard, and doing it per write is the cliff the batched
    /// eviction below exists to avoid (38,686 documents a second before the
    /// cap, 4,222 after, measured).
    shard_bytes: Box<[AtomicU64]>,
    /// Commit generations the index has completed. A record written in this
    /// generation or later is pinned, because the index cannot answer for it
    /// yet and dropping it would lose an acknowledged write.
    committed_through: AtomicU64,
    /// The generation writes are landing in now.
    generation: AtomicU64,
    /// See [`DocStore::writing_at`].
    log_at: AtomicU64,
    /// Bumped on every read, to order records for eviction.
    clock: AtomicU64,
    hash: RandomState,
    dict: RwLock<Dict>,
    /// Where bodies live, when they do not live in the heap.
    spill: Option<Spill>,
    /// Set while the body file is being rewritten.
    compacting: AtomicBool,
}

impl Default for MemDocStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemDocStore {
    pub fn new() -> Self {
        let hash = hash_state();
        let shards: Box<[RwLock<Shard>]> = (0..SHARDS)
            .map(|_| RwLock::new(Shard::with_hasher(hash.clone())))
            .collect();
        MemDocStore {
            shards,
            hash,
            dict: RwLock::new(Dict::Training(Vec::with_capacity(DICT_SAMPLES))),
            spill: None,
            compacting: AtomicBool::new(false),
            capacity: None,
            capacity_bytes: None,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            shard_bytes: (0..SHARDS).map(|_| AtomicU64::new(0)).collect(),
            committed_through: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            log_at: AtomicU64::new(0),
            clock: AtomicU64::new(0),
        }
    }

    /// A store that keeps bodies in a file at `path` instead of the heap.
    ///
    /// This is the shape to run a large corpus in: the map stays in memory,
    /// where it is needed for versioning and for deciding whether a document
    /// exists, and the bodies go to the page cache, which can evict them.
    ///
    /// `path` must not be inside a directory that snapshots copy, or every
    /// snapshot would carry the body file, garbage included.
    pub fn with_spill(path: impl AsRef<Path>) -> Result<Self> {
        let spill = Spill::create(path.as_ref()).map_err(|e| {
            WagonError::Storage(format!("docstore spill {}: {e}", path.as_ref().display()))
        })?;
        Ok(MemDocStore {
            spill: Some(spill),
            ..Self::new()
        })
    }

    /// Restore from a snapshot directory into a store that spills.
    ///
    /// The trait's `restore` cannot do this: it is handed the snapshot
    /// directory, and the body file must live outside it.
    pub fn restore_with_spill(dir: &Path, spill: impl AsRef<Path>) -> Result<Self> {
        let store = Self::with_spill(spill)?;
        store.load_snapshot(dir)?;
        Ok(store)
    }

    /// Give a body's space back, if it had any.
    fn release(&self, body: &Body) {
        if let (Some(spill), Body::Spilled { loc, .. }) = (&self.spill, body) {
            spill.released(loc.len);
        }
    }

    /// Rewrite the body file, dropping the bytes no record points at.
    ///
    /// Overwrites and deletes leave their bodies behind, so a store that is
    /// churned grows a file far larger than the documents in it. This copies
    /// the live bodies to a new file and repoints every record at them.
    ///
    /// Every shard is held for the duration, so writes wait. It is called
    /// when the waste is large enough to be worth that, and returns the bytes
    /// reclaimed. `Ok(0)` means there was nothing to do.
    pub fn compact_bodies(&self) -> Result<u64> {
        let Some(spill) = &self.spill else {
            return Ok(0);
        };
        // One compaction at a time. A second would rewrite a file the first is
        // still reading, and repoint records at offsets that are about to move.
        if self.compacting.swap(true, Ordering::AcqRel) {
            return Ok(0);
        }
        let result = self.compact_inner(spill);
        self.compacting.store(false, Ordering::Release);
        result
    }

    fn compact_inner(&self, spill: &Spill) -> Result<u64> {
        let before = spill.len();
        // Every shard, held at once: a body cannot move while a reader is
        // following the location that describes where it used to be.
        let mut guards: Vec<_> = self.shards.iter().map(|s| s.write()).collect();

        // Collect in a fixed order, then write back in that same order, so a
        // returned location belongs to the record that produced it.
        let mut locs = Vec::new();
        let mut owners = Vec::new();
        for (si, guard) in guards.iter().enumerate() {
            for (id, rec) in guard.iter() {
                if let Body::Spilled { loc, packed } = &rec.body {
                    locs.push(*loc);
                    owners.push((si, Arc::clone(id), *packed));
                }
            }
        }
        if locs.is_empty() {
            drop(guards);
            spill
                .clear()
                .map_err(|e| WagonError::Storage(format!("docstore compact: {e}")))?;
            return Ok(before);
        }

        let moved = spill
            .rewrite(&locs)
            .map_err(|e| WagonError::Storage(format!("docstore compact: {e}")))?;
        if moved.len() != owners.len() {
            return Err(WagonError::Storage(
                "docstore compact: rewrote a different number of bodies".into(),
            ));
        }
        for ((si, id, packed), loc) in owners.into_iter().zip(moved) {
            if let Some(rec) = guards[si].get_mut(&id) {
                rec.body = Body::Spilled { loc, packed };
            }
        }
        drop(guards);
        let after = spill.len();
        tracing::debug!(before, after, "docstore: body file rewritten");
        Ok(before.saturating_sub(after))
    }

    /// Rewrite the body file if enough of it is waste to be worth the pause.
    ///
    /// The size floor keeps a small store from compacting constantly: half of
    /// a few megabytes is not worth stopping writes for.
    fn maybe_compact(&self) {
        let Some(spill) = &self.spill else { return };
        if spill.len() < COMPACT_FLOOR_BYTES || spill.live_ratio() > COMPACT_BELOW {
            return;
        }
        if let Err(e) = self.compact_bodies() {
            tracing::warn!(error = %e, "docstore: body file not rewritten");
        }
    }

    /// How much of the body file is still reachable, or `None` without one.
    ///
    /// Overwrites and deletes leave their bytes behind, so this falls as a
    /// store is churned and is what a caller would watch to decide to rewrite.
    /// Keep at most `entries` records resident, dropping the
    /// least-recently-used beyond that.
    ///
    /// # What this changes
    ///
    /// Unset -- the default, and what every existing deployment does -- this
    /// store holds every document written, and a `get` that returns `None`
    /// means the document does not exist. Set, the store becomes a **cache**:
    /// a `get` returning `None` means the document is not resident, which may
    /// or may not be the same thing, and **the caller owes the fallback**.
    ///
    /// That fallback is the index. Since the store's version is written to
    /// the index's hidden version column, everything this store holds about a
    /// document -- body and version both -- can be read back from there, so a
    /// dropped record can be rebuilt whole. Without that column a
    /// compare-and-set against an evicted document could only refuse or
    /// guess, which is why the column came first.
    ///
    /// # Why the interlock
    ///
    /// This store exists so a `put` that has returned is visible to the next
    /// `get`, with no commit in between -- the index does not show a write
    /// until it commits. So a record written since the last commit **cannot**
    /// be evicted: the index cannot answer for it, and dropping it would turn
    /// an acknowledged write into a missing document.
    ///
    /// [`MemDocStore::committed_through`] is how the engine says a commit has
    /// finished. Call it *after* the commit, never before: calling it early
    /// is exactly the bug this interlock exists to prevent, and nothing here
    /// can detect it.
    ///
    /// # What a cap does not work with
    ///
    /// [`DocStore::persist`] walks every resident record, so a snapshot taken
    /// with a cap set would be missing whatever had been evicted. It refuses
    /// rather than writing a short snapshot.
    pub fn set_capacity(&mut self, entries: Option<usize>) {
        self.capacity = entries;
    }

    /// Bound the store by resident bytes instead of, or as well as, records.
    ///
    /// Whichever bound binds first wins: a store given both evicts when
    /// either is passed. Everything [`MemDocStore::set_capacity`] says about
    /// the caller owing a fallback, the commit interlock, and snapshots
    /// applies here unchanged -- this changes what counts as full, not what
    /// being full means.
    pub fn set_capacity_bytes(&mut self, bytes: Option<u64>) {
        self.capacity_bytes = bytes;
    }

    /// Reads answered from memory, and reads that were not.
    ///
    /// With a cap set this is the cache hit rate, and the number to watch
    /// when sizing one: a miss is a document the caller then has to rebuild
    /// from the index, which is a search where a hit was a hash lookup.
    /// Without a cap a miss means the document does not exist.
    ///
    /// Monotonic since the process started; take two readings and subtract.
    pub fn hit_miss(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    /// Resident bytes across every shard: bodies on the heap plus an
    /// estimate of per-record overhead. Spilled bodies are on disk and are
    /// not counted; [`MemDocStore::spill_bytes`] reports those.
    pub fn resident_bytes(&self) -> u64 {
        self.shard_bytes
            .iter()
            .map(|b| b.load(Ordering::Relaxed))
            .sum()
    }

    /// Both maintained under the shard's write lock, so `Relaxed` is enough:
    /// the lock is the ordering.
    fn add_bytes(&self, shard: usize, n: u64) {
        self.shard_bytes[shard].fetch_add(n, Ordering::Relaxed);
    }

    fn sub_bytes(&self, shard: usize, n: u64) {
        // Saturating rather than wrapping. A mismatched add and subtract is a
        // bug, and an underflow here would turn it into a store that believes
        // it holds sixteen exabytes and evicts everything on the next write.
        let slot = &self.shard_bytes[shard];
        let mut cur = slot.load(Ordering::Relaxed);
        while let Err(actual) = slot.compare_exchange_weak(
            cur,
            cur.saturating_sub(n),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            cur = actual;
        }
    }

    /// The index has committed every write up to and including `generation`,
    /// so records written in or before it may now be evicted.
    ///
    /// Call after the commit returns. See [`MemDocStore::set_capacity`].
    pub fn committed_through(&self, generation: u64) {
        self.committed_through
            .fetch_max(generation.saturating_add(1), Ordering::AcqRel);
        self.generation.fetch_max(generation + 1, Ordering::AcqRel);
    }

    /// Put an evicted record back, if it is still absent.
    ///
    /// Needed on the **write** path, not just the read path. `put` derives
    /// the next version from what it holds, so against an evicted record it
    /// would see no version at all: a compare-and-set would compare against
    /// zero and refuse, and an unconditional write would reset the version
    /// to one. The second is silent, and rewinding a version is exactly the
    /// corruption the index's version column exists to prevent -- so a
    /// bounded store must be given the record back before it is written to.
    ///
    /// Does nothing if the record is already resident, so a concurrent
    /// writer that got there first is not overwritten with a stale read.
    ///
    /// Returns whether it inserted.
    pub fn hydrate(&self, id: &DocId, version: Version, value: serde_json::Value) -> Result<bool> {
        let idx = self.shard_of(id);
        let mut guard = self.shards[idx].write();
        if guard.contains_key(id.as_str()) {
            return Ok(false);
        }
        let (body, _) = self.encode(serde_json::to_vec(&value)?)?;
        self.add_bytes(idx, body.heap_bytes() + RECORD_OVERHEAD_BYTES);
        guard.insert(
            Arc::from(id.as_str()),
            Record {
                version,
                body,
                // It came from the index, so the index can answer for it:
                // evictable again straight away.
                written_at: 0,
                touched: Arc::new(AtomicU64::new(self.clock.fetch_add(1, Ordering::Relaxed))),
            },
        );
        Ok(true)
    }

    /// Whether this store has a cap, and is therefore a cache whose misses
    /// a caller must answer from the index rather than treat as absence.
    pub fn is_bounded(&self) -> bool {
        self.capacity.is_some() || self.capacity_bytes.is_some()
    }

    /// Records resident now.
    pub fn resident(&self) -> usize {
        self.shards.iter().map(|s| s.read().len()).sum()
    }

    /// Drop least-recently-used records from one shard until it is within its
    /// share of the cap.
    ///
    /// Per shard rather than globally: a global order would need one lock
    /// across all sixty-four of them on every write, which is the contention
    /// this store is sharded to avoid. The cost is that the cap is honoured
    /// per shard, so a pathological id distribution evicts sooner than it
    /// strictly must. Ids are hashed, so that distribution does not arise by
    /// accident.
    fn evict_shard(&self, idx: usize, shard: &mut Shard) {
        if self.capacity.is_none() && self.capacity_bytes.is_none() {
            return;
        }
        // Whichever bound binds first. A store given both is full when
        // either says so, which is what someone who set both meant: a record
        // count to bound the table and a byte budget to bound the bodies.
        let per_shard = match self.capacity {
            Some(c) => (c / self.shards.len()).max(1),
            None => usize::MAX,
        };
        let bytes_per_shard = match self.capacity_bytes {
            Some(b) => (b / self.shards.len() as u64).max(1),
            None => u64::MAX,
        };
        let resident = self.shard_bytes[idx].load(Ordering::Relaxed);
        let over_bytes = resident > bytes_per_shard;
        // Evict in batches, down to the cap but only once the shard has drifted
        // a slice above it.
        //
        // Choosing the coldest record means reading every record's last-touch,
        // which is linear in the shard. Doing that per write, to remove the one
        // record that write pushed over, made the whole store linear per write
        // and the cap a performance cliff: measured on one laptop shard, 38,686
        // documents a second before the cap was reached and 4,222 a second
        // after it, flat, for as long as the load ran. Uncapped on the same
        // machine and corpus: 50,653 and climbing.
        //
        // A batch amortises that scan over the whole slice. The store may sit
        // this fraction above its cap between batches, which is the price:
        // --doc-cache-entries buys a bound, not an exact size.
        let slack = per_shard
            .checked_div(EVICTION_SLACK_DIVISOR)
            .unwrap_or(0)
            .max(1);
        if shard.len() <= per_shard.saturating_add(slack) && !over_bytes {
            return;
        }
        let floor = self.committed_through.load(Ordering::Acquire);
        // Only records the index can answer for are candidates.
        let mut candidates: Vec<(u64, Arc<str>)> = shard
            .iter()
            .filter(|(_, rec)| rec.written_at < floor)
            .map(|(id, rec)| (rec.touched.load(Ordering::Relaxed), Arc::clone(id)))
            .collect();
        if candidates.is_empty() {
            // Everything here is newer than the last commit. Going over the
            // cap is the right answer: the alternative is losing a write.
            return;
        }
        // How many to drop: enough to get under the record cap, and enough
        // to get under the byte budget. The byte figure is derived from the
        // shard's mean record size rather than by summing the victims --
        // choosing exactly the right set by size would mean sorting by size
        // and by coldness at once, and evicting a slightly wrong number of
        // the coldest records is a better trade than evicting the wrong
        // records.
        let by_count = shard.len().saturating_sub(per_shard);
        let by_bytes = if over_bytes {
            let mean = (resident / shard.len().max(1) as u64).max(1);
            ((resident - bytes_per_shard).div_ceil(mean)) as usize
        } else {
            0
        };
        let want = by_count.max(by_bytes).min(candidates.len());
        // The `want` coldest, not a total order: we never look at the rest, and
        // selection is linear where a sort is linearithmic.
        if want < candidates.len() {
            candidates.select_nth_unstable_by_key(want, |(touched, _)| *touched);
            candidates.truncate(want);
        }
        for (_, id) in candidates.into_iter().take(want) {
            if let Some(rec) = shard.remove(&id) {
                // The body's bytes in the spill file are reachable only
                // through this record, so they become garbage with it.
                self.release(&rec.body);
                self.sub_bytes(idx, rec.body.heap_bytes() + RECORD_OVERHEAD_BYTES);
            }
        }
        // Removing entries does not shrink the table: a `HashMap` keeps the
        // buckets it grew to, so a shard that held a million records holds a
        // million buckets' worth of memory after evicting down to a thousand.
        // Without this the cap bounds the record count and not the memory,
        // which is the whole point. Only when the table is mostly empty, so
        // that the rehash is not paid on every eviction.
        if shard.capacity() > 4 * shard.len().max(1) {
            shard.shrink_to_fit();
        }
    }

    pub fn spill_live_ratio(&self) -> Option<f64> {
        self.spill.as_ref().map(|s| s.live_ratio())
    }

    /// Bytes in the body file, garbage included, or `None` without one.
    pub fn spill_bytes(&self) -> Option<u64> {
        self.spill.as_ref().map(|s| s.len())
    }

    /// Encode a body for storage, and feed the trainer while it is still
    /// gathering. Returns the record's body and whether the sample is now full.
    fn encode(&self, json: Vec<u8>) -> Result<(Body, bool)> {
        let (body, full) = self.encode_in_heap(json);
        let body = match (&self.spill, body) {
            (Some(spill), Body::Plain(bytes)) => Body::Spilled {
                loc: spill
                    .append(&bytes)
                    .map_err(|e| WagonError::Storage(format!("docstore spill write: {e}")))?,
                packed: false,
            },
            (Some(spill), Body::Packed(bytes)) => Body::Spilled {
                loc: spill
                    .append(&bytes)
                    .map_err(|e| WagonError::Storage(format!("docstore spill write: {e}")))?,
                packed: true,
            },
            (_, body) => body,
        };
        Ok((body, full))
    }

    /// Compress the body if there is a dictionary, and feed the trainer if
    /// there is not yet one. The result is always in the heap; `encode` moves
    /// it to the body file when the store has one.
    fn encode_in_heap(&self, json: Vec<u8>) -> (Body, bool) {
        let guard = self.dict.read();
        match &*guard {
            Dict::Ready(dict) => {
                let packed = zstd::bulk::Compressor::with_prepared_dictionary(&dict.encoder)
                    .and_then(|mut c| c.compress(&json));
                match packed {
                    Ok(bytes) => (Body::Packed(bytes.into_boxed_slice()), false),
                    // A body that will not compress is still a body. Holding it
                    // plain costs memory; refusing the write would cost data.
                    Err(e) => {
                        tracing::warn!(error = %e, "docstore: body kept plain");
                        (Body::Plain(json.into_boxed_slice()), false)
                    }
                }
            }
            Dict::Off | Dict::Building => (Body::Plain(json.into_boxed_slice()), false),
            Dict::Training(samples) => {
                let full = samples.len() >= DICT_SAMPLES;
                drop(guard);
                if !full {
                    let mut w = self.dict.write();
                    if let Dict::Training(samples) = &mut *w {
                        if samples.len() < DICT_SAMPLES {
                            samples.push(json.clone());
                        }
                        let now_full = samples.len() >= DICT_SAMPLES;
                        return (Body::Plain(json.into_boxed_slice()), now_full);
                    }
                }
                (Body::Plain(json.into_boxed_slice()), full)
            }
        }
    }

    /// Build the dictionary from the gathered samples and repack every body
    /// held plain. Called once, by whichever writer filled the sample.
    fn train(&self) {
        let samples = {
            let mut w = self.dict.write();
            match &mut *w {
                Dict::Training(s) if s.len() >= DICT_SAMPLES => {
                    let taken = std::mem::take(s);
                    // Claim the work under the same lock that checked for it,
                    // so a second writer cannot also start training.
                    *w = Dict::Building;
                    taken
                }
                // Another writer got there first, or training is off.
                _ => return,
            }
        };
        let dict = match zstd::dict::from_samples(&samples, DICT_BYTES) {
            Ok(d) => Arc::new(Prepared::new(d)),
            Err(e) => {
                tracing::warn!(error = %e, "docstore: no dictionary, bodies stay plain");
                *self.dict.write() = Dict::Off;
                return;
            }
        };
        *self.dict.write() = Dict::Ready(dict.clone());

        // Repack what is already held. A shard at a time, so writers to other
        // shards keep running, and skipping anything already packed in case a
        // concurrent write beat us to it.
        let mut packed = 0usize;
        for shard in self.shards.iter() {
            let mut guard = shard.write();
            let mut comp = match zstd::bulk::Compressor::with_prepared_dictionary(&dict.encoder) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "docstore: repack skipped");
                    return;
                }
            };
            for rec in guard.values_mut() {
                let plain = match &rec.body {
                    Body::Plain(json) => Some(json.to_vec()),
                    // A spilled body written before the dictionary existed is
                    // read back, compressed, and appended again. Its old bytes
                    // stay in the file as garbage.
                    Body::Spilled { loc, packed: false } => match &self.spill {
                        Some(spill) => spill.read(*loc).ok(),
                        None => None,
                    },
                    _ => None,
                };
                let Some(plain) = plain else { continue };
                let Ok(bytes) = comp.compress(&plain) else {
                    continue;
                };
                match &self.spill {
                    Some(spill) => {
                        let Ok(loc) = spill.append(&bytes) else {
                            continue;
                        };
                        self.release(&rec.body);
                        rec.body = Body::Spilled { loc, packed: true };
                    }
                    None => rec.body = Body::Packed(bytes.into_boxed_slice()),
                }
                packed += 1;
            }
        }
        tracing::debug!(
            samples = samples.len(),
            packed,
            "docstore: dictionary trained"
        );
    }

    /// Decode a stored body back to JSON text.
    fn decode(&self, body: &Body) -> Result<Vec<u8>> {
        // Read a spilled body back first, then treat it exactly as a heap one.
        if let Body::Spilled { loc, packed } = body {
            let Some(spill) = &self.spill else {
                return Err(WagonError::Storage(
                    "docstore: spilled body with no body file".into(),
                ));
            };
            let bytes = spill
                .read(*loc)
                .map_err(|e| WagonError::Storage(format!("docstore spill read: {e}")))?;
            return if *packed {
                self.decode(&Body::Packed(bytes.into_boxed_slice()))
            } else {
                Ok(bytes)
            };
        }
        match body {
            Body::Plain(json) => Ok(json.to_vec()),
            Body::Spilled { .. } => unreachable!("handled above"),
            Body::Packed(bytes) => {
                let guard = self.dict.read();
                let Dict::Ready(dict) = &*guard else {
                    return Err(WagonError::Storage(
                        "docstore: packed body with no dictionary".into(),
                    ));
                };
                // Capacity is a bound, not an allocation of that size; bodies
                // here are small and this leaves room for the worst case.
                zstd::bulk::Decompressor::with_prepared_dictionary(&dict.decoder)
                    .and_then(|mut d| d.decompress(bytes, 16 * 1024 * 1024))
                    .map_err(|e| WagonError::Storage(format!("docstore decompress: {e}")))
            }
        }
    }

    /// Current version of a document, or 0 when it is absent.
    pub fn version(&self, id: &DocId) -> Version {
        self.shards[self.shard_of(id)]
            .read()
            .get(id.as_str())
            .map(|r| r.version)
            .unwrap_or(0)
    }

    pub fn contains(&self, id: &DocId) -> bool {
        self.shards[self.shard_of(id)]
            .read()
            .contains_key(id.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.shards.iter().all(|s| s.read().is_empty())
    }

    /// Hand every document to `f`, one shard at a time.
    ///
    /// A shard's lock is held only while that shard is walked, and the records
    /// are cloned out before `f` sees them, so a caller that writes back into
    /// the same store cannot deadlock against itself. The order is arbitrary --
    /// it is the sharding's order, not insertion order -- which is all a
    /// rebuild needs, since every document is written independently.
    pub fn for_each(&self, mut f: impl FnMut(DocId, Version, serde_json::Value)) {
        for shard in self.shards.iter() {
            let batch: Vec<(DocId, Version, Body)> = {
                let guard = shard.read();
                guard
                    .iter()
                    .map(|(id, r)| (DocId::from(id.to_string()), r.version, r.body.clone()))
                    .collect()
            };
            for (id, version, body) in batch {
                // A body that will not decode cannot be handed to `f`, whose
                // signature promises a `Value`; skipping it keeps a rebuild
                // going rather than losing every later document to one bad row.
                match self.decode(&body).and_then(|json| parse(&json)) {
                    Ok(value) => f(id, version, value),
                    Err(e) => tracing::error!(%id, error = %e, "docstore: unreadable body skipped"),
                }
            }
        }
    }

    /// How many documents the store holds.
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().len()).sum()
    }

    /// Drop every document. Used when an index is recreated.
    pub fn clear(&self) {
        for shard in self.shards.iter() {
            shard.write().clear();
        }
        if let Some(spill) = &self.spill {
            if let Err(e) = spill.clear() {
                tracing::warn!(error = %e, path = %spill.path().display(),
                    "docstore: body file not truncated");
            }
        }
    }

    /// Shard index from the *high* bits of the hash; the per-shard map uses the
    /// low bits for its buckets.
    #[inline]
    fn shard_of(&self, id: &str) -> usize {
        let mut h = self.hash.build_hasher();
        h.write(id.as_bytes());
        (h.finish() >> 56) as usize % SHARDS
    }
}

impl DocStore for MemDocStore {
    fn get(&self, id: &DocId) -> Result<Option<(Version, serde_json::Value)>> {
        let guard = self.shards[self.shard_of(id)].read();
        let Some(rec) = guard.get(id.as_str()) else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        };
        self.hits.fetch_add(1, Ordering::Relaxed);
        let (version, body) = (rec.version, rec.body.clone());
        // Recording the read under the read lock, through a cell rather than
        // by upgrading: a `get` must not queue behind writers, and an
        // eviction order that is slightly stale costs nothing but a slightly
        // worse choice of victim.
        let touched = Arc::clone(&rec.touched);
        drop(guard);
        touched.store(
            self.clock.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        Ok(Some((version, parse(&self.decode(&body)?)?)))
    }

    fn mget(&self, ids: &[DocId]) -> Result<Vec<Option<(Version, serde_json::Value)>>> {
        // Input order is preserved and misses stay in place as `None`, so the
        // caller can zip the result back against its own request.
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let found = {
                let guard = self.shards[self.shard_of(id)].read();
                guard.get(id.as_str()).map(|r| (r.version, r.body.clone()))
            };
            out.push(match found {
                Some((version, body)) => {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    Some((version, parse(&self.decode(&body)?)?))
                }
                None => {
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    None
                }
            });
        }
        Ok(out)
    }

    fn writing_at(&self, offset: wagon_core::LogOffset) {
        self.log_at.store(offset, Ordering::Release);
    }

    fn put(
        &self,
        id: &DocId,
        value: serde_json::Value,
        if_version: Option<Version>,
    ) -> Result<Version> {
        let idx = self.shard_of(id);
        let mut guard = self.shards[idx].write();
        let current = guard.get(id.as_str()).map(|r| r.version).unwrap_or(0);

        match if_version {
            // Upsert.
            None => {}
            // Create only: the document must not exist.
            Some(0) if current != 0 => return Err(WagonError::AlreadyExists(id.clone())),
            Some(0) => {}
            // Compare-and-set: the current version must match exactly. `actual: 0`
            // means the document is absent.
            Some(want) => version::check(want, current).map_err(|(expected, actual)| {
                WagonError::VersionConflict {
                    id: id.clone(),
                    expected,
                    actual,
                }
            })?,
        }

        let version = match current {
            0 => version::first(self.log_at.load(Ordering::Acquire)),
            _ => version::next(current),
        };
        let (body, sample_full) = self.encode(serde_json::to_vec(&value)?)?;
        match guard.get_mut(id.as_str()) {
            Some(rec) => {
                // The body being replaced is now unreachable; if it was in the
                // file, its bytes are garbage from here on.
                self.release(&rec.body);
                self.sub_bytes(idx, rec.body.heap_bytes());
                self.add_bytes(idx, body.heap_bytes());
                rec.version = version;
                rec.body = body;
            }
            None => {
                self.add_bytes(idx, body.heap_bytes() + RECORD_OVERHEAD_BYTES);
                guard.insert(
                    Arc::from(id.as_str()),
                    Record {
                        version,
                        body,
                        written_at: self.generation.load(Ordering::Acquire),
                        touched: Arc::new(AtomicU64::new(
                            self.clock.fetch_add(1, Ordering::Relaxed),
                        )),
                    },
                );
            }
        }
        // While the write lock is still held: the shard was just grown, and
        // this is the one place that knows it.
        self.evict_shard(idx, &mut guard);
        // The shard lock is released before training, which takes every shard's
        // write lock in turn and would otherwise deadlock against this one.
        drop(guard);
        if sample_full {
            self.train();
        }
        // After the lock, for the same reason training is: rewriting takes
        // every shard's write lock and would deadlock against this one.
        self.maybe_compact();
        Ok(version)
    }

    fn delete(&self, id: &DocId) -> Result<bool> {
        let idx = self.shard_of(id);
        let mut guard = self.shards[idx].write();
        let existed = match guard.remove(id.as_str()) {
            Some(rec) => {
                self.release(&rec.body);
                self.sub_bytes(idx, rec.body.heap_bytes() + RECORD_OVERHEAD_BYTES);
                true
            }
            None => false,
        };
        drop(guard);
        self.maybe_compact();
        Ok(existed)
    }

    fn count(&self) -> usize {
        self.shards.iter().map(|s| s.read().len()).sum()
    }

    fn needs_snapshot(&self) -> bool {
        // A bounded store is a cache over the index, which the same snapshot
        // writes and which carries every document's body and version. There
        // is nothing here a restore could not rebuild from it.
        !self.is_bounded()
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        // A snapshot is every document or it is not a snapshot. With a cap
        // set this store is a cache, and walking it would write whatever
        // happened to be resident -- a file that looks complete and is not,
        // which is worse than no file. The index holds body and version
        // both, so it is the thing to snapshot instead.
        // Either cap. A byte budget makes this a cache for exactly the same
        // reason a record count does, and checking only one of them would
        // write the short snapshot this refusal exists to prevent.
        if self.is_bounded() {
            return Err(WagonError::Storage(
                "this document store has a resident cap, so it is a cache and \
                 not the record of what exists: snapshot the index instead, \
                 which carries every document's body and version"
                    .into(),
            ));
        }
        std::fs::create_dir_all(dir)?;
        // Bodies are read back below. Anything still buffered is served from
        // the buffer, but flushing first means a snapshot is written from a
        // file that is complete on disk.
        if let Some(spill) = &self.spill {
            spill
                .flush()
                .map_err(|e| WagonError::Storage(format!("docstore spill flush: {e}")))?;
        }
        // bincode is not self-describing and `serde_json::Value` deserialises
        // through `deserialize_any`, so the document body is carried as its JSON
        // text. JSON is a lossless round trip for a `Value` that came from JSON,
        // and object keys are already in serde_json's canonical (sorted) order.
        let mut rows: Vec<PersistedDoc> = Vec::with_capacity(self.count());
        for shard in self.shards.iter() {
            let guard = shard.read();
            for (id, rec) in guard.iter() {
                // No re-serialisation: the stored bytes are already the JSON
                // text this file carries, and they are valid UTF-8 because only
                // `serde_json` output or input validated on restore is stored.
                rows.push(PersistedDoc {
                    id: id.to_string(),
                    version: rec.version,
                    json: String::from_utf8(self.decode(&rec.body)?).map_err(|e| {
                        WagonError::Storage(format!("docstore: body not utf-8: {e}"))
                    })?,
                });
            }
        }
        // Deterministic bytes for the same logical state.
        rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let payload = Persisted {
            format: FORMAT_VERSION,
            docs: rows,
        };

        let tmp = dir.join(format!("{DOCS_FILE}.tmp"));
        let final_path = dir.join(DOCS_FILE);
        {
            let file = std::fs::File::create(&tmp)?;
            // Compressed, because this file is the largest thing a Wagon deployment
            // keeps and the most repetitive: it holds every document's source JSON,
            // so every record repeats the same field names. It is also copied whole
            // into each snapshot -- the index's segments can be hard-linked and this
            // cannot -- which makes it the dominant cost of retaining snapshots.
            // Level 3 is zstd's default and compresses this shape several-fold for a
            // cost that is small beside the serialisation itself.
            let mut w = zstd::Encoder::new(BufWriter::new(file), ZSTD_LEVEL)
                .map_err(|e| WagonError::Storage(format!("docstore compress: {e}")))?;
            bincode::serialize_into(&mut w, &payload)
                .map_err(|e| WagonError::Storage(format!("docstore encode: {e}")))?;
            let mut w = w
                .finish()
                .map_err(|e| WagonError::Storage(format!("docstore compress finish: {e}")))?;
            use std::io::Write;
            w.flush()?;
        }
        std::fs::rename(&tmp, &final_path)?;
        tracing::debug!(docs = payload.docs.len(), dir = %dir.display(), "docstore persisted");
        Ok(())
    }

    fn restore(dir: &Path) -> Result<Self> {
        let store = MemDocStore::new();
        store.load_snapshot(dir)?;
        Ok(store)
    }
}

impl MemDocStore {
    /// Fill this store from a snapshot directory.
    fn load_snapshot(&self, dir: &Path) -> Result<()> {
        let path = dir.join(DOCS_FILE);
        let file = std::fs::File::open(&path)
            .map_err(|e| WagonError::Storage(format!("docstore open {}: {e}", path.display())))?;
        // A snapshot written before the store was compressed is still a valid one to
        // restore from, so the frame magic decides how to read it rather than a
        // version field inside a payload we cannot reach without deciding first.
        let mut reader = BufReader::new(file);
        let compressed = {
            let head = reader.fill_buf()?;
            head.starts_with(&ZSTD_MAGIC)
        };
        let payload: Persisted = if compressed {
            let dec = zstd::Decoder::new(reader)
                .map_err(|e| WagonError::Storage(format!("docstore decompress: {e}")))?;
            bincode::deserialize_from(dec)
        } else {
            bincode::deserialize_from(reader)
        }
        .map_err(|e| WagonError::Storage(format!("docstore decode: {e}")))?;
        if payload.format != FORMAT_VERSION {
            return Err(WagonError::Storage(format!(
                "docstore: unsupported format {} (expected {FORMAT_VERSION})",
                payload.format
            )));
        }
        for doc in payload.docs {
            // Validated, not parsed into a tree: a corrupt snapshot must still
            // fail here exactly as it did before, but a valid one should not pay
            // to build 59 million `Value`s only to drop them again.
            serde_json::from_str::<serde::de::IgnoredAny>(&doc.json)?;
            let (body, sample_full) = self.encode(doc.json.into_bytes())?;
            let shard = self.shard_of(&doc.id);
            self.shards[shard].write().insert(
                Arc::from(doc.id.as_str()),
                Record {
                    version: doc.version,
                    body,
                    // Restored from a snapshot, so already durable.
                    written_at: 0,
                    touched: Arc::new(AtomicU64::new(self.clock.fetch_add(1, Ordering::Relaxed))),
                },
            );
            if sample_full {
                self.train();
            }
        }
        tracing::debug!(docs = self.count(), dir = %dir.display(), "docstore restored");
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Persisted {
    format: u32,
    docs: Vec<PersistedDoc>,
}

#[derive(Serialize, Deserialize)]
struct PersistedDoc {
    id: String,
    version: Version,
    json: String,
}

#[cfg(test)]
mod tests;
