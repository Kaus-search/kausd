//! `--seed`: load a JSON corpus at boot, so `docker run wagond --seed demo.json`
//! answers a search straight away.
//!
//! Two shapes are accepted:
//!
//! * the full [`Seed`] object — schemas, documents per index and counter ops per
//!   index, which is what `deploy/seed/demo.json` is;
//! * a bare JSON array of [`Document`]s, which is what `examples/demo-corpus.json`
//!   is. It declares no index, so one is named with `--seed-index`, or inferred
//!   when the server holds exactly one.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use wagon_api::Engine;
use wagon_core::{CounterOp, DocId, Document, IndexSchema, Result, WagonError, WriteOp};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Seed {
    /// Index schemas to create. Existing indices are left alone.
    #[serde(default)]
    pub indices: Vec<IndexSchema>,
    /// Documents per index.
    #[serde(default)]
    pub documents: BTreeMap<String, Vec<Document>>,
    /// Counter ops per index, applied after the documents.
    #[serde(default)]
    pub counters: BTreeMap<String, Vec<SeedCounters>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedCounters {
    pub id: DocId,
    pub ops: Vec<CounterOp>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seeded {
    pub indices: usize,
    pub documents: usize,
    pub counters: usize,
}

/// Apply a seed corpus. Writes go through the normal path, so they land on the
/// WAL and survive the next restart.
pub fn load(engine: &dyn Engine, path: &Path, into: Option<&str>) -> Result<Seeded> {
    let bytes = std::fs::read(path)?;
    let seed = parse(&bytes, path, engine, into)?;

    let mut out = Seeded::default();
    for schema in seed.indices {
        engine.create_index(schema)?;
        out.indices += 1;
    }
    for (index, docs) in seed.documents {
        for doc in docs {
            engine.apply(
                &index,
                WriteOp::Index {
                    doc,
                    if_version: None,
                },
            )?;
            out.documents += 1;
        }
    }
    for (index, entries) in seed.counters {
        for SeedCounters { id, ops } in entries {
            engine.apply(&index, WriteOp::Counters { id, ops })?;
            out.counters += 1;
        }
    }
    for index in engine.list_indices()? {
        engine.refresh(&index)?;
    }
    tracing::info!(
        indices = out.indices,
        documents = out.documents,
        counters = out.counters,
        "seed loaded"
    );
    Ok(out)
}

/// Accept either shape, and resolve which index a bare array belongs to.
fn parse(bytes: &[u8], path: &Path, engine: &dyn Engine, into: Option<&str>) -> Result<Seed> {
    let raw: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| WagonError::BadRequest(format!("seed file {}: {e}", path.display())))?;

    if raw.is_array() {
        let documents: Vec<Document> = serde_json::from_value(raw)
            .map_err(|e| WagonError::BadRequest(format!("seed file {}: {e}", path.display())))?;
        let index = target_index(engine, into, path)?;
        return Ok(Seed {
            indices: Vec::new(),
            documents: BTreeMap::from([(index, documents)]),
            counters: BTreeMap::new(),
        });
    }

    serde_json::from_value(raw)
        .map_err(|e| WagonError::BadRequest(format!("seed file {}: {e}", path.display())))
}

/// Which index a bare array of documents goes into.
fn target_index(engine: &dyn Engine, into: Option<&str>, path: &Path) -> Result<String> {
    if let Some(name) = into {
        return Ok(name.to_string());
    }
    let mut indices = engine.list_indices()?;
    match indices.len() {
        1 => Ok(indices.remove(0)),
        0 => Err(WagonError::BadRequest(format!(
            "seed file {} is a bare array of documents and no index exists to load it into; \
             create one first, or use the object form that declares its own schema",
            path.display()
        ))),
        _ => Err(WagonError::BadRequest(format!(
            "seed file {} is a bare array of documents and this server holds {} indices; \
             name one with --seed-index",
            path.display(),
            indices.len()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wagon_core::query::Query;

    #[test]
    fn seeds_indices_documents_and_counters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "indices": [{
                    "name": "posts",
                    "fields": [{"name": "title", "type": "text"}],
                    "counters": [{"name": "likes", "type": "i64"}]
                }],
                "documents": {"posts": [{"id": "p1", "title": "hello"}]},
                "counters": {"posts": [{"id": "p1", "ops": [{"kind": "incr", "name": "likes", "by": 2}]}]}
            }))
            .unwrap(),
        )
        .unwrap();

        let engine = wagon_api::MemEngine::new();
        let seeded = load(&engine, &path, None).unwrap();
        assert_eq!(seeded.documents, 1);
        assert_eq!(engine.count("posts", &Query::MatchAll).unwrap(), 1);
    }

    /// `examples/demo-corpus.json` is a bare array: it declares no index, so the
    /// one that already exists is the one it loads into.
    #[test]
    fn a_bare_array_loads_into_the_only_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corpus.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!([
                {"id": "p1", "title": "hello"},
                {"id": "p2", "title": "world"}
            ]))
            .unwrap(),
        )
        .unwrap();

        let engine = wagon_api::MemEngine::new();
        engine
            .create_index(
                serde_json::from_value(serde_json::json!({
                    "name": "posts",
                    "fields": [{"name": "title", "type": "text"}]
                }))
                .unwrap(),
            )
            .unwrap();
        let seeded = load(&engine, &path, None).unwrap();
        assert_eq!(seeded.documents, 2);
        assert_eq!(engine.count("posts", &Query::MatchAll).unwrap(), 2);
    }

    #[test]
    fn a_bare_array_with_no_index_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corpus.json");
        std::fs::write(&path, b"[]").unwrap();
        let err = load(&wagon_api::MemEngine::new(), &path, None).unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert!(err.to_string().contains("--seed-index") || err.to_string().contains("no index"));
    }

    #[test]
    fn a_broken_seed_file_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let err = load(&wagon_api::MemEngine::new(), &path, None).unwrap_err();
        assert_eq!(err.status_code(), 400);
    }
}
