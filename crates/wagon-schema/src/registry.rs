//! The live set of index schemas, optionally backed by a directory of JSON files.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use wagon_core::{IndexSchema, Result, WagonError};

use crate::validate::{validate, validate_shard_count};

/// Extension of a persisted schema file.
pub const SCHEMA_FILE_EXT: &str = "json";

/// Index name to schema.
///
/// Thread-safe through a `std::sync::RwLock`: schema reads happen once per request
/// on a path that is already doing I/O, so the lock is never hot enough to justify a
/// dependency on `parking_lot`.
///
/// Schemas are handed out as `Arc<IndexSchema>`, so a long-running search keeps
/// reading the schema it started with even if the index is deleted underneath it.
///
/// # Persistence
///
/// With a directory, each index is one file, `{dir}/{name}.json`, holding exactly the
/// JSON an API caller would `PUT`. One file per index, rather than one file for the
/// whole registry, so a corrupt or hand-edited schema takes out one index instead of
/// the process. Writes go to a temporary file and are renamed into place, so a crash
/// mid-write leaves the previous schema intact.
#[derive(Debug)]
pub struct SchemaRegistry {
    dir: Option<PathBuf>,
    schemas: RwLock<BTreeMap<String, Arc<IndexSchema>>>,
}

impl Default for SchemaRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SchemaRegistry {
    /// An in-memory registry. Nothing is written to disk.
    pub fn new() -> Self {
        SchemaRegistry {
            dir: None,
            schemas: RwLock::new(BTreeMap::new()),
        }
    }

    /// Open (creating it if needed) a directory of schema files and load everything
    /// in it.
    ///
    /// Every loaded schema is validated: a file that no longer passes the current
    /// rules fails the open rather than being skipped, because starting with an
    /// index silently missing is worse than not starting.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        wagon_core::fsutil::create_dir_all(&dir)?;
        let registry = SchemaRegistry {
            dir: Some(dir),
            schemas: RwLock::new(BTreeMap::new()),
        };
        registry.reload()?;
        Ok(registry)
    }

    /// Directory this registry persists to, if any.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Discard the in-memory state and read every schema file again.
    pub fn reload(&self) -> Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let mut loaded = BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some(SCHEMA_FILE_EXT) {
                continue;
            }
            let schema = read_schema(&path)?;
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if stem != schema.name {
                return Err(WagonError::Schema(format!(
                    "schema file {} declares index {:?}: the file name and the index name \
                     must match, or deleting one index would delete another's file",
                    path.display(),
                    schema.name
                )));
            }
            validate(&schema)
                .map_err(|e| WagonError::Schema(format!("{}: {e}", path.display())))?;
            loaded.insert(schema.name.clone(), Arc::new(schema));
        }
        tracing::debug!(count = loaded.len(), dir = %dir.display(), "loaded schemas");
        *self.write() = loaded;
        Ok(())
    }

    /// Validate and register a new index.
    ///
    /// Fails with `WagonError::AlreadyExists` if the index is already registered;
    /// changing a schema in place would leave the existing segments indexed under
    /// the old definition, so it is deliberately not an upsert. Use [`Self::put`]
    /// when the caller really means "replace".
    pub fn create(&self, schema: IndexSchema) -> Result<Arc<IndexSchema>> {
        validate(&schema)?;
        validate_shard_count(&schema)?;
        let mut guard = self.write();
        if guard.contains_key(&schema.name) {
            return Err(WagonError::AlreadyExists(schema.name.clone()));
        }
        self.persist(&schema)?;
        let schema = Arc::new(schema);
        guard.insert(schema.name.clone(), schema.clone());
        tracing::info!(index = %schema.name, "index schema created");
        Ok(schema)
    }

    /// Validate and register an index, replacing any schema already under that name.
    ///
    /// The caller is responsible for whatever reindexing the change implies.
    pub fn put(&self, schema: IndexSchema) -> Result<Arc<IndexSchema>> {
        validate(&schema)?;
        let mut guard = self.write();
        self.persist(&schema)?;
        let schema = Arc::new(schema);
        guard.insert(schema.name.clone(), schema.clone());
        Ok(schema)
    }

    /// Schema of an index, or `WagonError::IndexNotFound`.
    pub fn get(&self, name: &str) -> Result<Arc<IndexSchema>> {
        self.try_get(name)
            .ok_or_else(|| WagonError::IndexNotFound(name.to_string()))
    }

    pub fn try_get(&self, name: &str) -> Option<Arc<IndexSchema>> {
        self.read().get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.read().contains_key(name)
    }

    /// Registered index names, sorted.
    pub fn list(&self) -> Vec<String> {
        self.read().keys().cloned().collect()
    }

    /// Every registered schema, sorted by name.
    pub fn all(&self) -> Vec<Arc<IndexSchema>> {
        self.read().values().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// Forget an index and delete its schema file.
    ///
    /// Only the schema: the index data itself belongs to wagon-index, which must be
    /// told separately.
    pub fn delete(&self, name: &str) -> Result<Arc<IndexSchema>> {
        let mut guard = self.write();
        let schema = guard
            .remove(name)
            .ok_or_else(|| WagonError::IndexNotFound(name.to_string()))?;
        if let Some(path) = self.path_for(name) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if let Some(dir) = path.parent() {
                wagon_core::fsutil::sync_dir(dir);
            }
        }
        tracing::info!(index = %name, "index schema deleted");
        Ok(schema)
    }

    fn path_for(&self, name: &str) -> Option<PathBuf> {
        self.dir
            .as_ref()
            .map(|dir| dir.join(format!("{name}.{SCHEMA_FILE_EXT}")))
    }

    /// Write one schema out, atomically. The name has passed [`validate`], so it is
    /// a safe file name.
    fn persist(&self, schema: &IndexSchema) -> Result<()> {
        let Some(path) = self.path_for(&schema.name) else {
            return Ok(());
        };
        let body = serde_json::to_vec_pretty(schema)
            .map_err(|e| WagonError::Internal(format!("serialising schema: {e}")))?;
        // This file is the index, as far as the next start is concerned.
        // Without it the documents are all on the disk and belong to nothing.
        wagon_core::fsutil::atomic_write(&path, &body)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Arc<IndexSchema>>> {
        self.schemas.read().expect("schema registry lock poisoned")
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, Arc<IndexSchema>>> {
        self.schemas.write().expect("schema registry lock poisoned")
    }
}

/// Read and parse one schema file. Does not validate.
pub fn read_schema(path: impl AsRef<Path>) -> Result<IndexSchema> {
    let path = path.as_ref();
    let body = fs::read(path)?;
    serde_json::from_slice(&body)
        .map_err(|e| WagonError::Schema(format!("{}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{counter, keyword, schema, text};
    use wagon_core::schema::CounterType;

    fn posts() -> IndexSchema {
        let mut s = schema("posts", vec![keyword("id"), text("title")]);
        s.counters = vec![counter("likes", CounterType::I64)];
        s
    }

    #[test]
    fn create_get_list_delete_in_memory() {
        let registry = SchemaRegistry::new();
        assert!(registry.is_empty());
        assert!(registry.get("posts").is_err());

        registry.create(posts()).unwrap();
        assert_eq!(registry.list(), ["posts"]);
        assert_eq!(registry.len(), 1);
        assert!(registry.contains("posts"));
        assert_eq!(registry.get("posts").unwrap().counters.len(), 1);

        registry.delete("posts").unwrap();
        assert!(registry.is_empty());
        assert!(!registry.contains("posts"));
    }

    #[test]
    fn create_rejects_an_invalid_schema() {
        let registry = SchemaRegistry::new();
        let mut bad = posts();
        bad.commit_interval_ms = 1;
        let e = registry.create(bad).unwrap_err();
        assert!(matches!(e, WagonError::Schema(_)));
        assert!(registry.is_empty());
    }

    #[test]
    fn create_twice_conflicts() {
        let registry = SchemaRegistry::new();
        registry.create(posts()).unwrap();
        let e = registry.create(posts()).unwrap_err();
        assert!(matches!(e, WagonError::AlreadyExists(_)));
        assert_eq!(e.status_code(), 409);
    }

    #[test]
    fn put_replaces() {
        let registry = SchemaRegistry::new();
        registry.create(posts()).unwrap();
        let mut changed = posts();
        changed.commit_interval_ms = 50;
        registry.put(changed).unwrap();
        assert_eq!(registry.get("posts").unwrap().commit_interval_ms, 50);
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn deleting_an_unknown_index_is_a_404() {
        let registry = SchemaRegistry::new();
        let e = registry.delete("nope").unwrap_err();
        assert!(matches!(e, WagonError::IndexNotFound(_)));
        assert_eq!(e.status_code(), 404);
    }

    #[test]
    fn get_hands_out_a_snapshot_that_survives_deletion() {
        let registry = SchemaRegistry::new();
        registry.create(posts()).unwrap();
        let held = registry.get("posts").unwrap();
        registry.delete("posts").unwrap();
        assert_eq!(held.name, "posts");
    }

    #[test]
    fn schemas_round_trip_through_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        {
            let registry = SchemaRegistry::open(dir.path()).unwrap();
            registry.create(posts()).unwrap();
            let mut other = schema("events", vec![keyword("id")]);
            other.commit_interval_ms = 2000;
            registry.create(other).unwrap();
            assert!(dir.path().join("posts.json").is_file());
        }

        let reopened = SchemaRegistry::open(dir.path()).unwrap();
        assert_eq!(reopened.list(), ["events", "posts"]);
        assert_eq!(*reopened.get("posts").unwrap(), posts());
        assert_eq!(reopened.get("events").unwrap().commit_interval_ms, 2000);
    }

    #[test]
    fn delete_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let registry = SchemaRegistry::open(dir.path()).unwrap();
        registry.create(posts()).unwrap();
        registry.delete("posts").unwrap();
        assert!(!dir.path().join("posts.json").exists());
        assert!(SchemaRegistry::open(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn put_overwrites_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let registry = SchemaRegistry::open(dir.path()).unwrap();
        registry.create(posts()).unwrap();
        let mut changed = posts();
        changed.commit_interval_ms = 77;
        registry.put(changed).unwrap();
        assert_eq!(
            SchemaRegistry::open(dir.path())
                .unwrap()
                .get("posts")
                .unwrap()
                .commit_interval_ms,
            77
        );
        // No leftover temporary files.
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["posts.json"]);
    }

    #[test]
    fn open_creates_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b/schemas");
        let registry = SchemaRegistry::open(&nested).unwrap();
        assert!(nested.is_dir());
        assert_eq!(registry.dir(), Some(nested.as_path()));
    }

    #[test]
    fn non_json_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("README.md"), b"not a schema").unwrap();
        fs::write(dir.path().join("posts.json.tmp"), b"{ broken").unwrap();
        let registry = SchemaRegistry::open(dir.path()).unwrap();
        assert!(registry.is_empty());
    }

    #[test]
    fn a_corrupt_schema_file_fails_the_open() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("posts.json"), b"{ not json").unwrap();
        assert!(SchemaRegistry::open(dir.path()).is_err());
    }

    #[test]
    fn an_invalid_schema_file_fails_the_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut bad = posts();
        bad.id_field = "nope".into();
        fs::write(
            dir.path().join("posts.json"),
            serde_json::to_vec(&bad).unwrap(),
        )
        .unwrap();
        let e = SchemaRegistry::open(dir.path()).unwrap_err();
        assert!(e.to_string().contains("id_field"), "{e}");
    }

    #[test]
    fn a_file_name_that_disagrees_with_the_index_name_fails_the_open() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("other.json"),
            serde_json::to_vec(&posts()).unwrap(),
        )
        .unwrap();
        let e = SchemaRegistry::open(dir.path()).unwrap_err();
        assert!(e.to_string().contains("must match"), "{e}");
    }

    #[test]
    fn reload_picks_up_an_externally_written_schema() {
        let dir = tempfile::tempdir().unwrap();
        let registry = SchemaRegistry::open(dir.path()).unwrap();
        fs::write(
            dir.path().join("posts.json"),
            serde_json::to_vec(&posts()).unwrap(),
        )
        .unwrap();
        assert!(registry.is_empty());
        registry.reload().unwrap();
        assert_eq!(registry.list(), ["posts"]);
    }

    #[test]
    fn the_registry_is_shared_across_threads() {
        let registry = Arc::new(SchemaRegistry::new());
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let registry = registry.clone();
                std::thread::spawn(move || {
                    let s = schema(format!("idx{i}"), vec![keyword("id")]);
                    registry.create(s).unwrap();
                    registry.get(&format!("idx{i}")).unwrap().name.clone()
                })
            })
            .collect();
        for h in handles {
            let name = h.join().unwrap();
            assert!(name.starts_with("idx"));
        }
        assert_eq!(registry.len(), 8);
    }

    #[test]
    fn serialised_schemas_use_the_api_json_shape() {
        let dir = tempfile::tempdir().unwrap();
        let registry = SchemaRegistry::open(dir.path()).unwrap();
        registry.create(posts()).unwrap();
        let body = fs::read_to_string(dir.path().join("posts.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["name"], "posts");
        assert_eq!(json["id_field"], "id");
        assert_eq!(json["fields"][0]["type"], "keyword");
        assert_eq!(json["fields"][1]["type"], "text");
        assert_eq!(json["counters"][0]["name"], "likes");
    }
}
