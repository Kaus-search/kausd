//! HNSW graphs, one per (segment, `dense_vector` field), built when a segment
//! is sealed and read back on the query path.
//!
//! # Why per segment, and why only once
//!
//! A Tantivy segment is immutable. Its documents, their ids and their fast
//! field columns never change after the commit that wrote it, so a graph over
//! those columns is valid for as long as the segment is, and is never
//! invalidated by a later write -- a later write lands in a *different*
//! segment. That is what makes "build it once and persist it" correct here,
//! and it is why [`crate::hnsw`] has no insert and no delete: there is nothing
//! for them to do.
//!
//! A merge produces a new segment with a new id and renumbered documents, so
//! its graph is a new graph. The old ones are swept.
//!
//! # Why beside the index and not inside it
//!
//! The files live in `<index_dir>/hnsw/`, not in the index directory proper.
//! Tantivy's `ManagedDirectory` garbage-collects by listing what it manages
//! and deleting the rest of *its* list, so an unmanaged file at the top level
//! would survive today -- but a subdirectory is not something a future
//! Tantivy, or a snapshot that copies the index directory wholesale, can
//! mistake for a segment file it half-recognises.
//!
//! # What is deliberately absent
//!
//! No fsync of the graph file, and no entry in `meta.json`. A graph is
//! derived: if it is missing, truncated or from a format this build does not
//! read, the query path falls back to the exhaustive scan and the next commit
//! rebuilds it. Treating it as durable state would buy nothing and would make
//! a torn write a startup failure instead of a slow query.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::RwLock;
use tantivy::SegmentReader;
use wagon_core::schema::{FieldType, Similarity};

use crate::fastfields::SegmentFastFields;
use crate::fields::FieldMap;
use crate::hnsw::{Hnsw, Point, MIN_NODES_FOR_GRAPH};

/// Subdirectory of the index directory that holds the graphs.
const GRAPH_DIR: &str = "hnsw";

/// Extension of a finished graph file.
const GRAPH_EXT: &str = "hnsw";

/// A segment's graph for one field, keyed by the segment's uuid and the Wagon
/// field name.
type Key = (String, String);

/// Every graph of one index, loaded on demand and remembered.
///
/// `None` against a key is a *negative* entry: this segment has no readable
/// graph for this field, so the query path should not stat the file again on
/// every request. It is correct to cache because a graph file, once written,
/// never changes -- and the builder replaces the entry itself when it writes
/// one, so the negative entry never outlives the absence it records.
pub struct VectorGraphs {
    dir: PathBuf,
    loaded: RwLock<HashMap<Key, Option<Arc<Hnsw>>>>,
}

/// A `dense_vector` field, as the builder needs it.
struct VectorField {
    name: String,
    slot: usize,
    dims: usize,
    similarity: Similarity,
}

/// Every `dense_vector` field of a schema that is readable while scoring.
///
/// A vector that is not `fast` has no column to build from, and `knn` already
/// refuses to compile against one, so skipping it here agrees with the query
/// path rather than producing a graph nothing can use.
fn vector_fields(fields: &FieldMap) -> Vec<VectorField> {
    fields
        .fields()
        .iter()
        .filter_map(|m| {
            let FieldType::DenseVector { dims, similarity } = m.def.ftype else {
                return None;
            };
            Some(VectorField {
                name: m.name.clone(),
                slot: m.fast_slot?,
                dims,
                similarity,
            })
        })
        .collect()
}

/// True when this schema has anything for a graph to be built over. Checked
/// before a builder thread is spawned, so an index without vectors pays
/// nothing for this feature.
pub fn has_vector_fields(fields: &FieldMap) -> bool {
    !vector_fields(fields).is_empty()
}

impl VectorGraphs {
    /// Attach to an index directory. Creates nothing until a graph is written.
    pub fn open(index_dir: &Path) -> VectorGraphs {
        VectorGraphs {
            dir: index_dir.join(GRAPH_DIR),
            loaded: RwLock::new(HashMap::new()),
        }
    }

    /// The graph for a segment and field, or `None` when there is not one this
    /// build can read.
    ///
    /// Every failure is a `None`: too small to have one, not built yet, a file
    /// from a newer format, a truncated file, a file somebody replaced with a
    /// photograph. The caller's answer to `None` is the exhaustive scan, which
    /// is exact, so there is no failure here worth turning into a query error.
    pub fn get(&self, segment: &SegmentReader, field: &str) -> Option<Arc<Hnsw>> {
        let key = (segment.segment_id().uuid_string(), field.to_string());
        if let Some(hit) = self.loaded.read().get(&key) {
            return hit.clone();
        }
        let graph = match Hnsw::load(self.path(&key.0, field)) {
            Ok(g) => Some(Arc::new(g)),
            Err(e) => {
                // Not found is the ordinary case -- most segments are under
                // the floor, and a freshly committed one has not been built
                // yet -- so it is not worth a log line. Anything else means a
                // file exists and is wrong, and a silent fallback to the scan
                // would hide that the graph has been dead for a month.
                if !is_not_found(&e) {
                    tracing::warn!(
                        segment = %key.0,
                        field,
                        error = %e,
                        "unreadable HNSW graph; this segment falls back to the exhaustive scan"
                    );
                }
                None
            }
        };
        self.loaded.write().insert(key, graph.clone());
        graph
    }

    /// Build and persist whatever is missing for these segments.
    ///
    /// Idempotent: a segment that already has a readable graph is skipped, so
    /// this can be called after every commit and only pays for new segments.
    /// Returns how many graphs it wrote.
    ///
    /// `cancelled` is read between one (segment, field) and the next. It is
    /// here because a shutdown must not wait for a backlog: a graph over a
    /// large segment takes minutes, and a process that waited for all of them
    /// would look hung. What a shutdown does still wait for is the one build
    /// already in flight -- `Hnsw::build` is a single call with nowhere to
    /// put a check, and interrupting it would leave a graph nobody could use.
    pub fn build_missing(
        &self,
        segments: &[SegmentReader],
        fields: &FieldMap,
        cancelled: &dyn Fn() -> bool,
    ) -> usize {
        let vector_fields = vector_fields(fields);
        if vector_fields.is_empty() {
            return 0;
        }
        let mut built = 0;
        for segment in segments {
            let id = segment.segment_id().uuid_string();
            for vf in &vector_fields {
                if cancelled() {
                    return built;
                }
                if self.get(segment, &vf.name).is_some() {
                    continue;
                }
                match self.build_one(segment, &id, fields, vf) {
                    Ok(true) => built += 1,
                    Ok(false) => {}
                    Err(e) => {
                        // A graph that cannot be written is a slow index, not
                        // a broken one, so this is logged and the commit that
                        // triggered it still stands.
                        tracing::warn!(
                            segment = %id,
                            field = %vf.name,
                            error = %e,
                            "could not build an HNSW graph; this segment stays on the exhaustive scan"
                        );
                    }
                }
            }
        }
        built
    }

    /// Build one graph. `Ok(false)` means the segment was under the floor.
    fn build_one(
        &self,
        segment: &SegmentReader,
        id: &str,
        fields: &FieldMap,
        vf: &VectorField,
    ) -> Result<bool, std::io::Error> {
        let ff = SegmentFastFields::open(fields, segment)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut flat: Vec<f32> = Vec::new();
        let mut docs: Vec<u32> = Vec::new();
        let mut buf: Vec<f32> = Vec::with_capacity(vf.dims);
        for doc in 0..segment.max_doc() {
            // Deleted documents are left out. They are dead weight in a graph
            // that outlives them, and the query path filters them anyway, so
            // including them would only make the search walk through corpses.
            // Documents deleted *after* this build are the ones the query path
            // has to handle, and it does.
            if segment.alive_bitset().is_some_and(|a| !a.is_alive(doc)) {
                continue;
            }
            buf.clear();
            ff.for_each_f64(vf.slot, doc, |v| buf.push(v as f32));
            // Same rule as the scan in `wagon-query`'s `knn`: a vector of the
            // wrong length is skipped, not scored against part of itself. The
            // two paths have to agree about which documents are candidates or
            // recall is measured against a different question.
            if buf.len() != vf.dims {
                continue;
            }
            flat.extend_from_slice(&buf);
            docs.push(doc);
        }
        if docs.len() < MIN_NODES_FOR_GRAPH {
            return Ok(false);
        }

        let points: Vec<Point<'_>> = docs
            .iter()
            .enumerate()
            .map(|(i, &doc)| Point {
                doc,
                vector: &flat[i * vf.dims..(i + 1) * vf.dims],
            })
            .collect();
        let started = std::time::Instant::now();
        let graph = Hnsw::build(points, vf.dims, vf.similarity);

        std::fs::create_dir_all(&self.dir)?;
        let final_path = self.path(id, &vf.name);
        // Written under a temporary name and renamed, because a reader may be
        // loading this file the instant it appears. A rename is atomic on
        // every filesystem Wagon runs on; a half-written file at the real name
        // is a graph that answers wrongly.
        let tmp = final_path.with_extension("hnsw.building");
        graph
            .save(&tmp)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        std::fs::rename(&tmp, &final_path)?;

        tracing::info!(
            segment = %id,
            field = %vf.name,
            nodes = graph.len(),
            dims = vf.dims,
            ms = started.elapsed().as_millis() as u64,
            "built an HNSW graph"
        );
        // Straight into the cache, which both saves the next query a load and
        // replaces the negative entry `get` left there a moment ago.
        self.loaded
            .write()
            .insert((id.to_string(), vf.name.clone()), Some(Arc::new(graph)));
        Ok(true)
    }

    /// Forget and delete the graphs of segments that no longer exist.
    ///
    /// Without this a merge-heavy index accumulates a graph file for every
    /// segment it ever had, and the cache holds every one of them in memory.
    pub fn sweep(&self, segments: &[SegmentReader]) {
        let live: std::collections::HashSet<String> = segments
            .iter()
            .map(|s| s.segment_id().uuid_string())
            .collect();
        self.loaded.write().retain(|(id, _), _| live.contains(id));

        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // A `.hnsw.building` file is one a crash left behind: the builder
            // renames into place and only ever sweeps before it builds, so
            // nothing is writing one while this runs.
            let stale = match segment_of(name) {
                Some(id) => !live.contains(id),
                None => name.ends_with(".building"),
            };
            if stale {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// The finished graph files of one segment.
    pub(crate) fn files_of(&self, segment: &str) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        entries
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().and_then(|n| n.to_str());
                name.and_then(segment_of) == Some(segment)
            })
            .collect()
    }

    /// Where a segment's graph for a field lives.
    ///
    /// The field name goes in unescaped, which is safe for two reasons worth
    /// stating because neither is obvious. `wagon-schema`'s `validate_field_name`
    /// allows only ASCII letters, digits, `_`, `-` and `.`, so a name can
    /// never carry a path separator out of this directory. And `segment_of`
    /// splits on the *first* `.`, so a field that contains one -- every
    /// subfield mapping does -- still leaves the segment id intact in front
    /// of it.
    fn path(&self, segment_id: &str, field: &str) -> PathBuf {
        self.dir.join(format!("{segment_id}.{field}.{GRAPH_EXT}"))
    }
}

/// The segment id a graph file belongs to, or `None` if the name is not one.
fn segment_of(file_name: &str) -> Option<&str> {
    let rest = file_name.strip_suffix(".hnsw")?;
    rest.split_once('.').map(|(id, _)| id)
}

/// True when the error is "the file is not there", which is the normal state
/// of a graph nobody has built.
fn is_not_found(e: &crate::hnsw::HnswIoError) -> bool {
    matches!(e, crate::hnsw::HnswIoError::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod name_tests {
    use super::*;

    /// The sweep decides what to delete by parsing the segment id back out
    /// of a file name, so the name has to be parseable. A field may legally
    /// contain a dot -- every JSON subfield mapping does -- and the id has to
    /// survive it, or the sweep would fail to recognise a live segment and
    /// delete its graph.
    #[test]
    fn a_field_name_with_a_dot_still_parses_back_to_its_segment() {
        let graphs = VectorGraphs::open(Path::new("/tmp/does-not-need-to-exist"));
        let id = "fc8f3356600547b380502f5ee801f862";

        for field in ["emb", "meta.embedding", "a.b.c"] {
            let path = graphs.path(id, field);
            let name = path.file_name().unwrap().to_str().unwrap();
            assert_eq!(
                segment_of(name),
                Some(id),
                "{field:?} produced {name}, which does not parse back"
            );
        }

        // Two fields of the same segment are two files, or one would silently
        // answer for the other.
        assert_ne!(graphs.path(id, "a.b"), graphs.path(id, "a"));
    }

    /// Everything else in the directory is either a graph of a segment that
    /// is gone or a build a crash abandoned, and `sweep` tells them apart by
    /// name alone.
    #[test]
    fn only_a_finished_graph_names_a_segment() {
        assert_eq!(segment_of("abc.emb.hnsw"), Some("abc"));
        assert_eq!(segment_of("abc.emb.hnsw.building"), None);
        assert_eq!(segment_of("abc.hnsw"), None);
        assert_eq!(segment_of("meta.json"), None);
    }
}
