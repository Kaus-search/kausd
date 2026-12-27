//! Snapshots kept in object storage.
//!
//! This is a [`SnapshotStore`] and nothing more. No consistency logic lives
//! here: what gets frozen, in what order and under which lock is decided in
//! [`crate::LocalSnapshotter`] and is the same wherever the bytes end up. A
//! snapshot is still *built* on local disk, because the three stores' `persist`
//! methods write files; this decides only where the finished directory goes.
//!
//! # The one thing object storage does not give you
//!
//! Everywhere else in this crate "complete" is a directory rename, which is
//! atomic. Object storage has no directory and no rename, so completeness has
//! to be built out of ordering instead:
//!
//! **Every file is uploaded before `CHECKPOINT.json`, and `CHECKPOINT.json` is
//! uploaded last.** [`list`](SnapshotStore::list) already treats a snapshot
//! without a checkpoint as incomplete, so an upload interrupted anywhere --
//! a crash, a network partition, a killed process -- leaves objects that no
//! restore will ever look at, exactly as an interrupted local snapshot does.
//!
//! The remote equivalent of `clean_staging` is a lifecycle rule on the prefix
//! that expires incomplete multipart uploads and, if you want the orphans gone
//! too, objects under ids with no checkpoint. Nothing here can do that safely
//! for you: this process cannot tell an abandoned upload from one another
//! writer is making right now.
//!
//! # Where the URL points
//!
//! `s3://bucket/prefix` and anything that speaks the S3 API, `file:///path`
//! for a local directory, and `memory://` for a store that exists only inside
//! the process. The last two are not toys -- they are what the tests use, so
//! the code under test is this code and not a stand-in for it.
//!
//! Credentials come from the environment the way the AWS tools read them:
//! `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, a profile, or
//! the instance role. `AWS_ENDPOINT` points at something that is not AWS.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use object_store::path::Path as ObjPath;
use object_store::{GetOptions, ObjectStore, PutOptions};
use wagon_core::{Result, WagonError};

use crate::store::{SnapshotStore, CHECKPOINT_FILE, STAGING_PREFIX};

fn storage<E: std::fmt::Display>(what: &str, e: E) -> WagonError {
    WagonError::Storage(format!("snapshot store: {what}: {e}"))
}

/// Snapshots in an object store.
pub struct RemoteSnapshotStore {
    store: Arc<dyn ObjectStore>,
    /// Prefix every snapshot sits under, from the URL's path.
    prefix: ObjPath,
    /// Local directory snapshots are built in before they are uploaded.
    scratch: PathBuf,
    /// Owned, because the rest of this crate is synchronous and the snapshot
    /// thread is a plain thread. See [`RemoteSnapshotStore::wait`].
    rt: tokio::runtime::Runtime,
    url: String,
}

impl std::fmt::Debug for RemoteSnapshotStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSnapshotStore")
            .field("url", &self.url)
            .field("scratch", &self.scratch)
            .finish()
    }
}

impl RemoteSnapshotStore {
    /// Open the store `url` points at, building snapshots under `scratch`.
    ///
    /// This does not check that the bucket exists or that the credentials
    /// work. Call [`check`](RemoteSnapshotStore::check) for that, at startup,
    /// where the error can still reach somebody.
    pub fn open(url: &str, scratch: impl Into<PathBuf>) -> Result<Self> {
        let parsed = url::Url::parse(url).map_err(|e| storage(&format!("bad url {url}"), e))?;

        // `parse_url` builds an S3 client with `AmazonS3Builder::new()`, which
        // reads nothing from the environment. Used as-is it would ignore
        // AWS_ACCESS_KEY_ID, AWS_REGION, AWS_ENDPOINT and the rest, so every
        // real bucket would fail to authenticate -- and it would fail at the
        // first backup, long after the repository was registered and believed
        // to be working. `from_env` is the whole difference between a backup
        // target and the appearance of one.
        let (store, prefix): (Box<dyn ObjectStore>, ObjPath) = if parsed.scheme() == "s3" {
            let prefix = ObjPath::parse(parsed.path())
                .map_err(|e| storage(&format!("bad path in {url}"), e))?;
            let built = object_store::aws::AmazonS3Builder::from_env()
                .with_url(url)
                .build()
                .map_err(|e| storage(&format!("open {url}"), e))?;
            (Box::new(built), prefix)
        } else {
            object_store::parse_url(&parsed).map_err(|e| storage(&format!("open {url}"), e))?
        };
        let scratch = scratch.into();
        std::fs::create_dir_all(&scratch)?;
        // One worker is right: this does a handful of concurrent uploads from
        // one thread at a time, and a snapshot is not on anybody's hot path.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("wagon-snapshot-io")
            .build()
            .map_err(|e| storage("runtime", e))?;
        Ok(RemoteSnapshotStore {
            store: Arc::from(store),
            prefix,
            scratch,
            rt,
            url: url.to_string(),
        })
    }

    /// Confirm the store can actually be listed, so a misconfigured bucket
    /// fails at startup rather than at the first snapshot.
    pub fn check(&self) -> Result<()> {
        let store = Arc::clone(&self.store);
        let prefix = self.prefix.clone();
        self.wait(async move {
            let mut stream = store.list(Some(&prefix));
            // One entry is enough to prove the call works, and an empty
            // prefix is a perfectly good answer.
            match stream.next().await {
                Some(Err(e)) => Err(e),
                _ => Ok(()),
            }
        })
        .map_err(|e| storage(&format!("cannot list {}", self.url), e))
    }

    /// The immediate child "directories" of this prefix.
    ///
    /// A repository holds `<index>/<snapshot>/...`, so this is how the indices
    /// in one are found. Object storage has no directories, only keys that
    /// share a prefix, so this asks for a delimited listing and takes the
    /// common prefixes -- the one listing operation that does not walk every
    /// object under the bucket, which on a repository holding many snapshots
    /// is the difference between one request and thousands.
    pub fn child_prefixes(&self) -> Result<Vec<String>> {
        let store = Arc::clone(&self.store);
        let prefix = self.prefix.clone();
        let res = self
            .wait(async move { store.list_with_delimiter(Some(&prefix)).await })
            .map_err(|e| storage(&format!("cannot list {}", self.url), e))?;

        let mut out: Vec<String> = res
            .common_prefixes
            .iter()
            .filter_map(|p| p.parts().next_back().map(|part| part.as_ref().to_string()))
            // A staging directory is not an index.
            .filter(|name| !name.starts_with(STAGING_PREFIX))
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Run a future on the owned runtime, from any thread.
    ///
    /// `Runtime::block_on` panics when the caller is already inside a runtime,
    /// and a snapshot can be triggered from an HTTP handler as well as from
    /// the snapshot thread. Handing the work to the runtime and waiting on a
    /// channel works from either, at the cost of blocking the calling thread,
    /// which is what every other call in this crate does anyway.
    fn wait<F>(&self, fut: F) -> F::Output
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.rt.spawn(async move {
            let _ = tx.send(fut.await);
        });
        rx.recv()
            .expect("the snapshot runtime dropped a task without answering")
    }

    /// Where snapshot `id` lives.
    fn key(&self, id: &str, rest: &str) -> ObjPath {
        let mut p = self.prefix.clone();
        p = p.join(id);
        for part in rest.split('/').filter(|s| !s.is_empty()) {
            p = p.join(part);
        }
        p
    }

    /// Every file under `dir`, as paths relative to it, with `/` separators.
    fn walk(dir: &FsPath) -> Result<Vec<(PathBuf, String)>> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(at) = stack.pop() {
            for entry in std::fs::read_dir(&at)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path
                    .strip_prefix(dir)
                    .map_err(|e| storage("relative path", e))?;
                let key = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((path, key));
            }
        }
        // Deterministic, so a failed publish retries in the same order and the
        // logs of two runs can be compared.
        out.sort_by(|a, b| a.1.cmp(&b.1));
        Ok(out)
    }

    /// The order files go up in: everything else first, the checkpoint last.
    ///
    /// This is the commit discipline of the whole backend, so it is a function
    /// that can be asserted on rather than a comment above a loop. Object
    /// storage has no atomic rename, so the checkpoint landing last is the
    /// only thing that makes a half-finished upload invisible.
    fn upload_order(files: Vec<(PathBuf, String)>) -> Vec<(PathBuf, String)> {
        let (checkpoint, rest): (Vec<_>, Vec<_>) =
            files.into_iter().partition(|(_, k)| k == CHECKPOINT_FILE);
        let mut out = rest;
        out.extend(checkpoint);
        out
    }

    fn put_file(&self, from: &FsPath, to: ObjPath) -> Result<()> {
        let bytes = std::fs::read(from)?;
        let store = Arc::clone(&self.store);
        // `put` and `get` live on `ObjectStoreExt`, which is not dyn-safe --
        // it returns `impl Future`. The `_opts` forms are the object-safe
        // surface, and the defaults are exactly what those convenience
        // methods pass.
        self.wait(async move {
            store
                .put_opts(&to, bytes.into(), PutOptions::default())
                .await
        })
        .map(|_| ())
        .map_err(|e| storage(&format!("upload {}", from.display()), e))
    }

    /// Keys under snapshot `id`, with the `<prefix>/<id>/` part removed.
    fn keys_under(&self, id: &str) -> Result<Vec<(ObjPath, String)>> {
        let store = Arc::clone(&self.store);
        let under = self.key(id, "");
        let base = under.clone();
        let metas = self
            .wait(async move {
                store
                    .list(Some(&under))
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .collect::<std::result::Result<Vec<_>, _>>()
            })
            .map_err(|e| storage(&format!("list {id}"), e))?;
        Ok(metas
            .into_iter()
            .filter_map(|m| {
                let rel = m.location.as_ref().strip_prefix(base.as_ref())?;
                Some((m.location.clone(), rel.trim_start_matches('/').to_string()))
            })
            .collect())
    }
}

impl RemoteSnapshotStore {
    /// Delete these objects, treating an already-absent one as done.
    ///
    /// `delete_stream` is the object-safe way to delete; the single-object
    /// `delete` is on `ObjectStoreExt`, which is not dyn-safe. On S3 the
    /// stream form also batches, which a per-object loop would not.
    fn delete_all(&self, locations: Vec<ObjPath>, id: &str) -> Result<()> {
        if locations.is_empty() {
            return Ok(());
        }
        let store = Arc::clone(&self.store);
        let errors: Vec<object_store::Error> = self.wait(async move {
            let stream = futures::stream::iter(locations.into_iter().map(Ok)).boxed();
            store
                .delete_stream(stream)
                .filter_map(|r| async move {
                    match r {
                        Ok(_) => None,
                        // Already gone is the state we wanted.
                        Err(object_store::Error::NotFound { .. }) => None,
                        Err(e) => Some(e),
                    }
                })
                .collect()
                .await
        });
        match errors.into_iter().next() {
            Some(e) => Err(storage(&format!("delete {id}"), e)),
            None => Ok(()),
        }
    }
}

impl SnapshotStore for RemoteSnapshotStore {
    fn describe(&self) -> String {
        self.url.clone()
    }

    fn staging_dir(&self, id: &str) -> Result<PathBuf> {
        let dir = self.scratch.join(format!("{STAGING_PREFIX}{id}"));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn publish(&self, id: &str, staging: &FsPath) -> Result<()> {
        let files = Self::walk(staging)?;
        if !files.iter().any(|(_, key)| key == CHECKPOINT_FILE) {
            return Err(WagonError::Storage(format!(
                "snapshot store: {id} has no {CHECKPOINT_FILE} to commit with"
            )));
        }

        // Until the checkpoint lands, this snapshot does not exist as far as
        // `list` is concerned, so a failure anywhere before the last upload
        // leaves nothing a restore can see.
        let ordered = Self::upload_order(files);
        let count = ordered.len();
        for (path, key) in &ordered {
            self.put_file(path, self.key(id, key))?;
        }

        // The local copy has served its purpose.
        let _ = std::fs::remove_dir_all(staging);
        tracing::debug!(id, files = count, url = %self.url, "snapshot uploaded");
        Ok(())
    }

    fn fetch(&self, id: &str, into: &FsPath) -> Result<()> {
        let keys = self.keys_under(id)?;
        if keys.is_empty() {
            return Err(WagonError::Storage(format!(
                "snapshot store: {id} is not in {}",
                self.url
            )));
        }
        std::fs::create_dir_all(into)?;
        for (location, rel) in keys {
            let dest = into.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let store = Arc::clone(&self.store);
            let bytes = self
                .wait(async move {
                    store
                        .get_opts(&location, GetOptions::default())
                        .await?
                        .bytes()
                        .await
                })
                .map_err(|e| storage(&format!("download {id}"), e))?;
            std::fs::write(&dest, &bytes)?;
        }
        Ok(())
    }

    fn list(&self) -> Result<Vec<String>> {
        let store = Arc::clone(&self.store);
        let prefix = self.prefix.clone();
        let base = prefix.clone();
        let metas = self
            .wait(async move {
                store
                    .list(Some(&prefix))
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .collect::<std::result::Result<Vec<_>, _>>()
            })
            .map_err(|e| storage("list", e))?;

        // A snapshot is one whose checkpoint is there. Anything else is an
        // upload that did not finish, and is invisible by design.
        let mut ids: Vec<String> = metas
            .into_iter()
            .filter_map(|m| {
                let rel = m
                    .location
                    .as_ref()
                    .strip_prefix(base.as_ref())?
                    .trim_start_matches('/');
                let (id, file) = rel.split_once('/')?;
                (file == CHECKPOINT_FILE && !id.starts_with(STAGING_PREFIX)).then(|| id.to_string())
            })
            .collect();
        // Ids sort lexicographically in the order they were taken.
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    fn delete(&self, id: &str) -> Result<()> {
        // The checkpoint goes first, so a delete interrupted part-way leaves a
        // snapshot that `list` already ignores rather than one it would offer
        // to restore from with half its files gone.
        let keys = self.keys_under(id)?;
        let checkpoint = self.key(id, CHECKPOINT_FILE);
        self.delete_all(vec![checkpoint.clone()], id)?;
        let rest: Vec<ObjPath> = keys
            .into_iter()
            .map(|(location, _)| location)
            .filter(|location| location != &checkpoint)
            .collect();
        self.delete_all(rest, id)
    }

    fn clean_staging(&self) -> Result<usize> {
        // Local scratch only. Objects from an upload that did not finish are
        // left to a lifecycle rule: this process cannot tell one of those from
        // an upload another writer is making at this moment.
        let mut removed = 0;
        if !self.scratch.exists() {
            return Ok(0);
        }
        for entry in std::fs::read_dir(&self.scratch)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(STAGING_PREFIX) && entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store backed by memory, which is the real code path: the backend
    /// under test is `RemoteSnapshotStore`, not a stand-in for it.
    fn store() -> (RemoteSnapshotStore, tempfile::TempDir) {
        let scratch = tempfile::tempdir().unwrap();
        let s = RemoteSnapshotStore::open("memory:///snaps", scratch.path()).unwrap();
        (s, scratch)
    }

    /// Build a snapshot directory with a checkpoint and some files, one nested.
    fn stage(s: &RemoteSnapshotStore, id: &str) -> PathBuf {
        let dir = s.staging_dir(id).unwrap();
        std::fs::write(dir.join(CHECKPOINT_FILE), br#"{"offsets":{}}"#).unwrap();
        std::fs::write(dir.join("docstore.bin"), b"documents").unwrap();
        std::fs::create_dir_all(dir.join("index")).unwrap();
        std::fs::write(dir.join("index").join("meta.json"), b"{}").unwrap();
        dir
    }

    #[test]
    fn the_checkpoint_is_the_last_thing_uploaded() {
        let files = vec![
            (PathBuf::from("/a"), CHECKPOINT_FILE.to_string()),
            (PathBuf::from("/b"), "docstore.bin".to_string()),
            (PathBuf::from("/c"), "index/meta.json".to_string()),
        ];
        let order = RemoteSnapshotStore::upload_order(files);
        assert_eq!(
            order.last().unwrap().1,
            CHECKPOINT_FILE,
            "the checkpoint is the commit record and must go up last"
        );
        assert_eq!(order.len(), 3, "nothing may be dropped from the upload");
    }

    #[test]
    fn upload_order_keeps_every_file_when_there_is_no_checkpoint() {
        let files = vec![
            (PathBuf::from("/b"), "docstore.bin".to_string()),
            (PathBuf::from("/c"), "index/meta.json".to_string()),
        ];
        assert_eq!(RemoteSnapshotStore::upload_order(files).len(), 2);
    }

    #[test]
    fn a_published_snapshot_is_listed() {
        let (s, _scratch) = store();
        assert!(s.list().unwrap().is_empty());
        let dir = stage(&s, "snap-1");
        s.publish("snap-1", &dir).unwrap();
        assert_eq!(s.list().unwrap(), vec!["snap-1".to_string()]);
    }

    #[test]
    fn snapshots_are_listed_oldest_first() {
        let (s, _scratch) = store();
        for id in ["snap-3", "snap-1", "snap-2"] {
            let dir = stage(&s, id);
            s.publish(id, &dir).unwrap();
        }
        assert_eq!(s.list().unwrap(), vec!["snap-1", "snap-2", "snap-3"]);
    }

    #[test]
    fn publishing_without_a_checkpoint_is_refused() {
        let (s, _scratch) = store();
        let dir = s.staging_dir("snap-1").unwrap();
        std::fs::write(dir.join("docstore.bin"), b"documents").unwrap();
        let err = s.publish("snap-1", &dir).unwrap_err();
        assert!(
            err.to_string().contains(CHECKPOINT_FILE),
            "the error should name what is missing, got: {err}"
        );
        // And nothing was uploaded under a name a restore could find.
        assert!(s.list().unwrap().is_empty());
    }

    #[test]
    fn an_upload_that_stopped_before_the_checkpoint_is_invisible() {
        let (s, _scratch) = store();
        // Exactly what an interrupted publish leaves: every file but the
        // commit record.
        let dir = stage(&s, "snap-1");
        for (path, key) in RemoteSnapshotStore::walk(&dir)
            .unwrap()
            .into_iter()
            .filter(|(_, k)| k != CHECKPOINT_FILE)
        {
            s.put_file(&path, s.key("snap-1", &key)).unwrap();
        }
        assert!(
            s.list().unwrap().is_empty(),
            "a snapshot with no checkpoint must not be offered to a restore"
        );
    }

    #[test]
    fn fetch_brings_back_every_file_including_nested_ones() {
        let (s, _scratch) = store();
        let dir = stage(&s, "snap-1");
        s.publish("snap-1", &dir).unwrap();

        let into = tempfile::tempdir().unwrap();
        s.fetch("snap-1", into.path()).unwrap();
        assert_eq!(
            std::fs::read(into.path().join(CHECKPOINT_FILE)).unwrap(),
            br#"{"offsets":{}}"#
        );
        assert_eq!(
            std::fs::read(into.path().join("docstore.bin")).unwrap(),
            b"documents"
        );
        assert_eq!(
            std::fs::read(into.path().join("index").join("meta.json")).unwrap(),
            b"{}"
        );
    }

    #[test]
    fn fetching_a_snapshot_that_is_not_there_is_an_error() {
        let (s, _scratch) = store();
        let into = tempfile::tempdir().unwrap();
        assert!(s.fetch("nope", into.path()).is_err());
    }

    #[test]
    fn delete_removes_every_object_of_the_snapshot() {
        let (s, _scratch) = store();
        for id in ["snap-1", "snap-2"] {
            let dir = stage(&s, id);
            s.publish(id, &dir).unwrap();
        }
        s.delete("snap-1").unwrap();
        assert_eq!(s.list().unwrap(), vec!["snap-2".to_string()]);
        assert!(s.keys_under("snap-1").unwrap().is_empty());
        // The one left is untouched.
        assert_eq!(s.keys_under("snap-2").unwrap().len(), 3);
    }

    #[test]
    fn deleting_twice_is_not_an_error() {
        let (s, _scratch) = store();
        let dir = stage(&s, "snap-1");
        s.publish("snap-1", &dir).unwrap();
        s.delete("snap-1").unwrap();
        s.delete("snap-1").unwrap();
    }

    #[test]
    fn a_local_path_is_never_offered_for_a_remote_snapshot() {
        let (s, _scratch) = store();
        assert_eq!(s.local_path("snap-1"), None);
    }

    #[test]
    fn clean_staging_removes_the_local_scratch_and_nothing_else() {
        let (s, scratch) = store();
        let _ = s.staging_dir("snap-1").unwrap();
        let _ = s.staging_dir("snap-2").unwrap();
        std::fs::write(scratch.path().join("keep-me"), b"not a staging dir").unwrap();
        assert_eq!(s.clean_staging().unwrap(), 2);
        assert_eq!(s.clean_staging().unwrap(), 0);
        assert!(scratch.path().join("keep-me").exists());
    }

    #[test]
    fn staging_a_second_time_starts_from_empty() {
        let (s, _scratch) = store();
        let dir = s.staging_dir("snap-1").unwrap();
        std::fs::write(dir.join("leftover"), b"from a failed attempt").unwrap();
        let again = s.staging_dir("snap-1").unwrap();
        assert!(!again.join("leftover").exists());
    }

    #[test]
    fn a_file_url_round_trips_through_a_real_directory() {
        // Same code, a different backend: this is what points the thing at a
        // bucket, so it is worth knowing the URL parsing works for more than
        // `memory://`.
        let bucket = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let url = format!("file://{}", bucket.path().display());
        let s = RemoteSnapshotStore::open(&url, scratch.path()).unwrap();
        s.check().unwrap();

        let dir = stage(&s, "snap-1");
        s.publish("snap-1", &dir).unwrap();
        assert_eq!(s.list().unwrap(), vec!["snap-1".to_string()]);

        let into = tempfile::tempdir().unwrap();
        s.fetch("snap-1", into.path()).unwrap();
        assert_eq!(
            std::fs::read(into.path().join("index").join("meta.json")).unwrap(),
            b"{}"
        );
    }

    #[test]
    fn describe_names_where_the_snapshots_go() {
        let (s, _scratch) = store();
        assert!(s.describe().contains("memory://"));
    }
}
