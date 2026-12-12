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
//! Sharded exactly like `kaus-counters`: one `parking_lot::RwLock` per shard so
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
//! | `Some(0)` | the document must be absent | [`KausError::AlreadyExists`] |
//! | `Some(v)` | the current version must equal `v` | [`KausError::VersionConflict`] |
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
use kaus_core::error::{KausError, Result};
use kaus_core::store::DocStore;
use kaus_core::{DocId, Version};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, BufWriter};
use std::path::Path;
use std::sync::Arc;

/// Number of independent lock-protected maps the keyspace is split into.
pub const SHARDS: usize = 64;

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

#[derive(Debug, Clone)]
struct Record {
    version: Version,
    /// The document's source, as the JSON text it was written as.
    json: Box<[u8]>,
}

/// Parse a stored body back into a `Value`.
///
/// Only bytes that `serde_json` itself produced, or that were validated on the
/// way in, are ever stored, so a failure here means the store was corrupted in
/// memory rather than that a caller sent something bad.
#[inline]
fn parse(json: &[u8]) -> Result<serde_json::Value> {
    Ok(serde_json::from_slice(json)?)
}

type Shard = HashMap<Arc<str>, Record, RandomState>;

/// Sharded in-memory versioned document store.
#[derive(Debug)]
pub struct MemDocStore {
    shards: Box<[RwLock<Shard>]>,
    hash: RandomState,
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
        MemDocStore { shards, hash }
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
            let batch: Vec<(DocId, Version, Box<[u8]>)> = {
                let guard = shard.read();
                guard
                    .iter()
                    .map(|(id, r)| (DocId::from(id.to_string()), r.version, r.json.clone()))
                    .collect()
            };
            for (id, version, json) in batch {
                // A body that will not parse cannot be handed to `f`, whose
                // signature promises a `Value`; skipping it keeps a rebuild
                // going rather than losing every later document to one bad row.
                match parse(&json) {
                    Ok(value) => f(id, version, value),
                    Err(e) => tracing::error!(%id, error = %e, "docstore: unparsable body skipped"),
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
            return Ok(None);
        };
        let (version, json) = (rec.version, rec.json.clone());
        drop(guard);
        Ok(Some((version, parse(&json)?)))
    }

    fn mget(&self, ids: &[DocId]) -> Result<Vec<Option<(Version, serde_json::Value)>>> {
        // Input order is preserved and misses stay in place as `None`, so the
        // caller can zip the result back against its own request.
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let found = {
                let guard = self.shards[self.shard_of(id)].read();
                guard.get(id.as_str()).map(|r| (r.version, r.json.clone()))
            };
            out.push(match found {
                Some((version, json)) => Some((version, parse(&json)?)),
                None => None,
            });
        }
        Ok(out)
    }

    fn put(
        &self,
        id: &DocId,
        value: serde_json::Value,
        if_version: Option<Version>,
    ) -> Result<Version> {
        let mut guard = self.shards[self.shard_of(id)].write();
        let current = guard.get(id.as_str()).map(|r| r.version).unwrap_or(0);

        match if_version {
            // Upsert.
            None => {}
            // Create only: the document must not exist.
            Some(0) if current != 0 => return Err(KausError::AlreadyExists(id.clone())),
            Some(0) => {}
            // Compare-and-set: the current version must match exactly. `actual: 0`
            // means the document is absent.
            Some(expected) if current != expected => {
                return Err(KausError::VersionConflict {
                    id: id.clone(),
                    expected,
                    actual: current,
                })
            }
            Some(_) => {}
        }

        let version = current + 1;
        let json: Box<[u8]> = serde_json::to_vec(&value)?.into_boxed_slice();
        match guard.get_mut(id.as_str()) {
            Some(rec) => {
                rec.version = version;
                rec.json = json;
            }
            None => {
                guard.insert(Arc::from(id.as_str()), Record { version, json });
            }
        }
        Ok(version)
    }

    fn delete(&self, id: &DocId) -> Result<bool> {
        let mut guard = self.shards[self.shard_of(id)].write();
        Ok(guard.remove(id.as_str()).is_some())
    }

    fn count(&self) -> usize {
        self.shards.iter().map(|s| s.read().len()).sum()
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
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
                    json: String::from_utf8(rec.json.to_vec()).map_err(|e| {
                        KausError::Storage(format!("docstore: body not utf-8: {e}"))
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
            // Compressed, because this file is the largest thing a Kaus deployment
            // keeps and the most repetitive: it holds every document's source JSON,
            // so every record repeats the same field names. It is also copied whole
            // into each snapshot -- the index's segments can be hard-linked and this
            // cannot -- which makes it the dominant cost of retaining snapshots.
            // Level 3 is zstd's default and compresses this shape several-fold for a
            // cost that is small beside the serialisation itself.
            let mut w = zstd::Encoder::new(BufWriter::new(file), ZSTD_LEVEL)
                .map_err(|e| KausError::Storage(format!("docstore compress: {e}")))?;
            bincode::serialize_into(&mut w, &payload)
                .map_err(|e| KausError::Storage(format!("docstore encode: {e}")))?;
            let mut w = w
                .finish()
                .map_err(|e| KausError::Storage(format!("docstore compress finish: {e}")))?;
            use std::io::Write;
            w.flush()?;
        }
        std::fs::rename(&tmp, &final_path)?;
        tracing::debug!(docs = payload.docs.len(), dir = %dir.display(), "docstore persisted");
        Ok(())
    }

    fn restore(dir: &Path) -> Result<Self> {
        let path = dir.join(DOCS_FILE);
        let file = std::fs::File::open(&path)
            .map_err(|e| KausError::Storage(format!("docstore open {}: {e}", path.display())))?;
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
                .map_err(|e| KausError::Storage(format!("docstore decompress: {e}")))?;
            bincode::deserialize_from(dec)
        } else {
            bincode::deserialize_from(reader)
        }
        .map_err(|e| KausError::Storage(format!("docstore decode: {e}")))?;
        if payload.format != FORMAT_VERSION {
            return Err(KausError::Storage(format!(
                "docstore: unsupported format {} (expected {FORMAT_VERSION})",
                payload.format
            )));
        }
        let store = MemDocStore::new();
        for doc in payload.docs {
            // Validated, not parsed into a tree: a corrupt snapshot must still
            // fail here exactly as it did before, but a valid one should not pay
            // to build 59 million `Value`s only to drop them again.
            serde_json::from_str::<serde::de::IgnoredAny>(&doc.json)?;
            let shard = store.shard_of(&doc.id);
            store.shards[shard].write().insert(
                Arc::from(doc.id.as_str()),
                Record {
                    version: doc.version,
                    json: doc.json.into_bytes().into_boxed_slice(),
                },
            );
        }
        tracing::debug!(docs = store.count(), dir = %dir.display(), "docstore restored");
        Ok(store)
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
