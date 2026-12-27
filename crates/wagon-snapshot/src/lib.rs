//! Consistent snapshot and restore of all stores plus log offsets.
//!
//! A Wagon index is three stores — the Tantivy index, the counter store and the
//! doc store — each with its own write path and its own idea of when it is
//! durable. A snapshot is the one artefact that makes them agree: it captures
//! all three *plus* the [`Checkpoint`] of log offsets, so a booting replica can
//! restore it and replay the log from exactly the right place.
//!
//! # Why the three stores must be frozen together
//!
//! Suppose the counters were persisted a few milliseconds after the index.
//! Events applied in that window would be present in the counter files and
//! absent from the index files. On restore, the writer replays from the recorded
//! offset — and those events get applied to the counters a *second* time, so
//! every `Incr` in the window double-counts, while the index gets them for the
//! first time. The snapshot is internally consistent in neither direction. There
//! is no repair for this after the fact: nothing in the files records which
//! events each store had seen.
//!
//! So the ordering requirement is not "persist in a particular order" but
//! "persist with no event applied in between", and the locking is what delivers
//! it:
//!
//! 1. Take every [`wagon_ingest::ApplyGate`]. Each writer takes its gate around
//!    every event it applies, so holding it means the writer is *between*
//!    events, never inside one. No partially-applied event can be captured.
//! 2. Commit the index, then `persist` all three stores into a staging
//!    directory. Their relative order is irrelevant now — nothing can change
//!    underneath them — which is the point of doing it this way rather than
//!    inventing a persist ordering and hoping.
//! 3. Read the checkpoint **from the gate, inside the same critical section**.
//!    The gate owns the authoritative `next_offset`, so the offset recorded in
//!    the snapshot is provably the one matching the files just written. A
//!    checkpoint fetched before taking the lock would be a *lower bound*, and a
//!    lower bound means replaying events the files already contain.
//! 4. Release the gate. Everything after this — fsync, publish, prune — is on
//!    immutable staged files and holds no lock.
//!
//! The cost is honest and worth stating: writes stall for the duration of step
//! 2. That is bounded by how long the three `persist` calls take, which is why
//! the snapshot interval is a tuning knob and why step 2 does the minimum
//! possible before the gate is dropped.
//!
//! # Why a crash mid-snapshot cannot hurt
//!
//! The snapshot is built in a staging directory that [`SnapshotStore::list`]
//! never returns, and becomes visible by a single `rename` after its contents
//! have been fsynced. A crash before the rename leaves the staging directory
//! behind — ignored, and swept up by `clean_staging` — and the previous
//! snapshot untouched. A crash after it leaves a complete snapshot. There is no
//! third state.
//!
//! # Restoring
//!
//! [`LocalSnapshotter::restore_latest`] **replaces the live store directories
//! wholesale** and returns the checkpoint. It is a boot-time operation and must
//! be called *before* the stores are constructed: it puts files on disk, it does
//! not reach into a running store's memory. The sequence is:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use wagon_core::store::Snapshotter;
//! # use wagon_snapshot::{LiveDirs, LocalSnapshotter};
//! # fn boot() -> wagon_core::Result<()> {
//! let live = LiveDirs::under("/var/lib/wagon/posts");
//! let snapshotter = LocalSnapshotter::new("/var/lib/wagon/posts/snapshots", live.clone(), 3)?;
//!
//! let checkpoint = snapshotter.restore_latest()?;      // files are now on disk
//! let resume_from = checkpoint
//!     .as_ref()
//!     .and_then(|c| c.offsets.get("wal").copied())
//!     .unwrap_or(0);
//! // ... construct the three stores from `live`, then a Writer with `resume_from`,
//! // then attach them with `snapshotter.with_stores(..)` so snapshots can be taken.
//! # let _ = resume_from;
//! # Ok(())
//! # }
//! ```
//!
//! That wholesale replacement is also what makes the writer's replay idempotent;
//! see the module docs on `wagon_ingest::writer` for the other half of the
//! argument.

pub mod remote;
pub mod repository;
pub mod store;

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use wagon_core::event::Checkpoint;
use wagon_core::store::{CounterStore, DocStore, Snapshotter};
use wagon_core::{LogOffset, Result, WagonError};
use wagon_ingest::{fsutil, ApplyGate, IndexSink};

pub use store::{LocalDirStore, SnapshotStore, CHECKPOINT_FILE, STAGING_PREFIX};

const MANIFEST_FILE: &str = "MANIFEST.json";
/// What the fields of the index in this snapshot mean. In every backup, and in
/// a local snapshot only when the index in it was rebuilt under a new schema.
pub const SCHEMA_FILE: &str = "schema.json";
const FORMAT_VERSION: u32 = 1;

/// The live, in-use directory of each store. These are **scratch**: a boot
/// replaces them from the newest snapshot, so nothing may be kept here that is
/// not either in a snapshot or replayable from the log.
#[derive(Debug, Clone)]
pub struct LiveDirs {
    pub index: PathBuf,
    pub counters: PathBuf,
    pub docs: PathBuf,
}

impl LiveDirs {
    /// The conventional layout: `<root>/index`, `<root>/counters`, `<root>/docs`.
    pub fn under(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        LiveDirs {
            index: root.join("index"),
            counters: root.join("counters"),
            docs: root.join("docs"),
        }
    }
}

/// The running stores, plus the gate that serialises against the writer.
///
/// Attach with [`LocalSnapshotter::with_stores`]. Without it a snapshotter can
/// still `list` and `restore_latest` — which is exactly what a booting process
/// needs, before any store exists.
pub struct SnapshotStores {
    pub index: Arc<dyn IndexSink>,
    pub counters: Arc<dyn CounterStore>,
    pub docs: Arc<dyn DocStore>,
    /// From `Writer::gate()`, one per write stream. Holding them all means
    /// every writer is between events, which is what makes the files on disk
    /// and the offsets recorded beside them describe the same moment.
    pub gates: Vec<Arc<ApplyGate>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    format_version: u32,
    id: String,
    taken_at: i64,
    /// Where each store's files live inside the snapshot.
    dirs: Vec<String>,
}

/// Takes and restores consistent snapshots of all three stores.
///
/// "Local" is about where the snapshot is *built*: always on local disk, because
/// the stores' `persist` methods write files. Where it is *kept* is the
/// [`SnapshotStore`] backend's business — [`LocalDirStore`] by default, object
/// storage later.
pub struct LocalSnapshotter {
    backend: Arc<dyn SnapshotStore>,
    live: LiveDirs,
    /// Scratch used when restoring from a backend that is not on this disk.
    work_dir: PathBuf,
    retain: usize,
    stores: Option<SnapshotStores>,
    /// Serialises `snapshot`, so staging directories cannot collide and two
    /// snapshots cannot claim the same sequence number.
    taking: Mutex<()>,
    taken: AtomicUsize,
    /// The checkpoint of the newest snapshot this instance has published or
    /// restored. Kept in memory because readiness probes ask for it every few
    /// seconds, and answering from the backend would list a directory -- or a
    /// bucket -- each time.
    last: Mutex<Option<Checkpoint>>,
}

impl LocalSnapshotter {
    /// Snapshots as directories under `root`, keeping the `retain` most recent.
    pub fn new(root: impl AsRef<Path>, live: LiveDirs, retain: usize) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let backend = Arc::new(LocalDirStore::new(&root)?);
        let work = root.join(".restore-work");
        Ok(Self::with_backend(backend, live, work, retain))
    }

    /// Snapshots kept by some other backend; see [`store::s3`].
    pub fn with_backend(
        backend: Arc<dyn SnapshotStore>,
        live: LiveDirs,
        work_dir: impl Into<PathBuf>,
        retain: usize,
    ) -> Self {
        LocalSnapshotter {
            backend,
            live,
            work_dir: work_dir.into(),
            // Keeping zero snapshots would mean deleting the one just taken, so
            // the floor is one. Retention is about disk, never about having none.
            retain: retain.max(1),
            stores: None,
            taking: Mutex::new(()),
            taken: AtomicUsize::new(0),
            last: Mutex::new(None),
        }
    }

    /// Attach the running stores so snapshots can actually be taken.
    pub fn with_stores(mut self, stores: SnapshotStores) -> Self {
        self.stores = Some(stores);
        self
    }

    pub fn live_dirs(&self) -> &LiveDirs {
        &self.live
    }

    /// How many snapshots this instance has taken. For metrics and tests.
    pub fn taken(&self) -> usize {
        self.taken.load(Ordering::Relaxed)
    }

    /// Where a restart would resume from: the checkpoint of the newest snapshot
    /// published or restored here, or `None` if there is none.
    ///
    /// Not the apply gate's durable point, which cannot tell "nothing has been
    /// snapshotted" from "a snapshot was taken at offset zero" and does not
    /// know when.
    pub fn last_checkpoint(&self) -> Option<Checkpoint> {
        self.last.lock().clone()
    }

    /// Take a snapshot now, with the checkpoint read from the apply gate.
    pub fn snapshot_now(&self) -> Result<String> {
        self.snapshot(&Checkpoint::default())
    }

    /// Delete all but the `retain` most recent snapshots, and sweep up any
    /// staging directory left by an interrupted snapshot.
    pub fn prune(&self) -> Result<usize> {
        let _swept = self.backend.clean_staging()?;
        let ids = self.oldest_first()?;
        if ids.len() <= self.retain {
            return Ok(0);
        }
        let doomed = &ids[..ids.len() - self.retain];
        for id in doomed {
            tracing::info!(id = %id, "pruning snapshot");
            self.backend.delete(id)?;
        }
        Ok(doomed.len())
    }

    /// Read the checkpoint recorded with a snapshot without restoring it.
    /// Where snapshot `id` sits on this filesystem, if the backend keeps it here.
    ///
    /// `None` for a backend that does not -- object storage, once there is one --
    /// in which case a caller that needs the bytes must `fetch` them instead.
    pub fn snapshot_path(&self, id: &str) -> Option<PathBuf> {
        self.backend.local_path(id)
    }

    pub fn checkpoint_of(&self, id: &str) -> Result<Checkpoint> {
        match self.backend.local_path(id) {
            Some(dir) => read_checkpoint(&dir),
            None => {
                let scratch = self.work_dir.join(id);
                self.backend.fetch(id, &scratch)?;
                let cp = read_checkpoint(&scratch);
                let _ = std::fs::remove_dir_all(&scratch);
                cp
            }
        }
    }

    /// Take a snapshot of a rebuilt index in place of the live one, with the
    /// counters and documents as they are, and `schema` beside it.
    ///
    /// Publishing it is one rename, so a crash leaves the old index or the new
    /// one. The schema is in the snapshot because the index cannot be opened
    /// without it, and the two must not be able to come apart.
    pub fn snapshot_rebuilt(
        &self,
        index: &dyn IndexSink,
        schema: &wagon_core::IndexSchema,
    ) -> Result<String> {
        self.take(&Checkpoint::default(), index, Some(schema))
    }

    /// Make a snapshot taken on another node this shard's newest.
    pub fn adopt(&self, staged: &Path) -> Result<String> {
        let _serialised = self.taking.lock();
        self.backend.clean_staging()?;
        let seq = self.next_seq()?;
        let id = format!("snap-{seq:020}-{:013}", wagon_ingest::now_ms());
        let staging = self.backend.staging_dir(&id)?;
        wagon_ingest::fsutil::link_or_copy_dir_all(staged, &staging)?;
        self.backend.publish(&id, &staging)?;
        self.prune()?;
        Ok(id)
    }

    /// What the newest snapshot covers, and the schema it carries, if any.
    pub fn newest(&self) -> Result<Option<(Checkpoint, Option<wagon_core::IndexSchema>)>> {
        let Some(id) = self.oldest_first()?.pop() else {
            return Ok(None);
        };
        let schema = match self.backend.local_path(&id) {
            Some(dir) if dir.join(SCHEMA_FILE).exists() => {
                let bytes = std::fs::read(dir.join(SCHEMA_FILE))?;
                Some(serde_json::from_slice(&bytes).map_err(|e| {
                    WagonError::Storage(format!("snapshot {id}: unreadable schema: {e}"))
                })?)
            }
            _ => None,
        };
        Ok(Some((self.checkpoint_of(&id)?, schema)))
    }

    fn take(
        &self,
        checkpoint: &Checkpoint,
        index: &dyn IndexSink,
        schema: Option<&wagon_core::IndexSchema>,
    ) -> Result<String> {
        let _serialised = self.taking.lock();

        self.backend.clean_staging()?;
        let seq = self.next_seq()?;
        let id = format!("snap-{seq:020}-{:013}", wagon_ingest::now_ms());
        let staging = self.backend.staging_dir(&id)?;

        let built = (|| -> Result<Checkpoint> {
            let cp = self.freeze_into(&staging, checkpoint, index)?;
            fsutil::atomic_write(
                &staging.join(MANIFEST_FILE),
                &serde_json::to_vec_pretty(&Manifest {
                    format_version: FORMAT_VERSION,
                    id: id.clone(),
                    taken_at: cp.taken_at,
                    dirs: vec!["index".into(), "counters".into(), "docs".into()],
                })
                .map_err(|e| WagonError::Internal(e.to_string()))?,
            )?;
            if let Some(schema) = schema {
                fsutil::atomic_write(
                    &staging.join(SCHEMA_FILE),
                    &serde_json::to_vec_pretty(schema)
                        .map_err(|e| WagonError::Internal(e.to_string()))?,
                )?;
            }
            // Written last inside the staging directory, mirroring the rule the
            // object-storage backend will have to follow explicitly: the
            // checkpoint is what marks a snapshot complete.
            fsutil::atomic_write(
                &staging.join(CHECKPOINT_FILE),
                &serde_json::to_vec_pretty(&cp).map_err(|e| WagonError::Internal(e.to_string()))?,
            )?;
            Ok(cp)
        })();

        let cp = match built {
            Ok(cp) => cp,
            Err(e) => {
                // Leave nothing half-built behind; the previous snapshot is
                // untouched either way because we never wrote outside staging.
                let _ = self.backend.clean_staging();
                return Err(e);
            }
        };

        self.backend.publish(&id, &staging)?;

        // Only now is the log below this offset disposable. Marking it before
        // the publish would let the writer release WAL segments covered by a
        // snapshot that does not exist yet.
        let stores = self.stores()?;
        for gate in &stores.gates {
            if let Some(offset) = cp.offsets.get(gate.source()) {
                gate.set_durable(*offset);
            }
        }
        *self.last.lock() = Some(cp.clone());

        self.taken.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            id = %id, offsets = ?cp.offsets, backend = %self.backend.describe(),
            "snapshot published"
        );
        self.prune()?;
        Ok(id)
    }

    fn stores(&self) -> Result<&SnapshotStores> {
        self.stores.as_ref().ok_or_else(|| {
            WagonError::Internal(
                "this snapshotter has no stores attached; call with_stores() before snapshotting"
                    .into(),
            )
        })
    }

    /// Every snapshot here, in the order they were made.
    ///
    /// The ids this type gives out sort that way. Anything else in the
    /// directory was put there, by restoring a backup or by fetching what a
    /// leader published, before this node took a snapshot of its own on top of
    /// it. Sorted by name alone, a backup called `weekly` is newer than every
    /// `snap-...` that follows it: each restart would go back to the backup,
    /// and each prune would delete the snapshots since.
    fn oldest_first(&self) -> Result<Vec<String>> {
        let mut ids = self.backend.list()?;
        ids.sort_by_key(|id| parse_seq(id).is_some());
        Ok(ids)
    }

    /// Next sequence number, one past the highest already published. Sequence
    /// numbers are zero-padded into the id so ids sort in the order they were
    /// taken, which is what makes "the last one" mean "the newest one".
    fn next_seq(&self) -> Result<u64> {
        let highest = self
            .backend
            .list()?
            .iter()
            .filter_map(|id| parse_seq(id))
            .max()
            .unwrap_or(0);
        Ok(highest + 1)
    }

    /// Steps 1-3 of the module docs: everything that happens under the gate.
    fn freeze_into(
        &self,
        staging: &Path,
        caller: &Checkpoint,
        index: &dyn IndexSink,
    ) -> Result<Checkpoint> {
        let stores = self.stores()?;
        let index_dir = staging.join("index");
        let counters_dir = staging.join("counters");
        let docs_dir = staging.join("docs");
        std::fs::create_dir_all(&index_dir)?;
        std::fs::create_dir_all(&counters_dir)?;
        std::fs::create_dir_all(&docs_dir)?;

        // (1) Every writer is now between events and stays there. The gates
        //     are taken in the order the stores list them, and that order is
        //     the same everywhere, so two snapshots can never deadlock against
        //     each other.
        let guards: Vec<_> = stores.gates.iter().map(|g| g.lock()).collect();

        // (2) Commit the index first: persisting uncommitted index state would
        //     capture an index older than the offsets we are about to record.
        //     After that the three stores can be written in any order, because
        //     nothing can change while the gates are held.
        index.commit()?;
        index.persist(&index_dir)?;
        stores.counters.persist(&counters_dir)?;
        // Skipped when the document store is a cache over the index: the
        // index is in this same snapshot and carries every document's body
        // and version, so there is nothing here to lose. Asking anyway would
        // fail, and failing here would abandon the whole snapshot -- index
        // included -- which would turn a memory setting into a durability
        // regression.
        if stores.docs.needs_snapshot() {
            stores.docs.persist(&docs_dir)?;
        } else {
            tracing::debug!("document store is a cache; snapshotting the index only");
        }

        // (3) The authoritative offsets, read in the same critical section.
        //     One per stream, each under its own source name, so a restore
        //     resumes every stream where this snapshot left it.
        // Built from a gate's own checkpoint rather than an empty one, so the
        // time the stores were frozen comes along with the offsets instead of
        // being left at zero.
        let mut checkpoint = Checkpoint::default();
        for guard in &guards {
            let one = guard.checkpoint();
            checkpoint.taken_at = checkpoint.taken_at.max(one.taken_at);
            for (name, offset) in one.offsets {
                checkpoint.offsets.insert(name, offset);
            }
        }
        // Logs this snapshotter does not own are carried from the caller's
        // checkpoint as-is.
        let ours: Vec<&str> = stores.gates.iter().map(|g| g.source()).collect();
        for (name, offset) in &caller.offsets {
            if !ours.contains(&name.as_str()) {
                checkpoint.offsets.insert(name.clone(), *offset);
            }
        }
        drop(guards); // (4) writes resume

        Ok(checkpoint)
    }
}

impl Snapshotter for LocalSnapshotter {
    /// Take a consistent snapshot of all three stores plus the log offsets.
    ///
    /// The `checkpoint` argument contributes offsets for *other* sources only.
    /// The offset for this writer's own log is read from the apply gate while
    /// the stores are frozen, because only that value is provably the one that
    /// matches the files being written. Pass `&Checkpoint::default()` — or use
    /// [`LocalSnapshotter::snapshot_now`] — in the single-log case.
    ///
    /// Returns the snapshot id.
    fn snapshot(&self, checkpoint: &Checkpoint) -> Result<String> {
        // Fails before creating anything when there is nothing to snapshot.
        let index = self.stores()?.index.clone();
        self.take(checkpoint, index.as_ref(), None)
    }

    /// Restore the newest snapshot over the live store directories and return
    /// its checkpoint.
    ///
    /// Boot-time only: this writes files, it does not reload a running store's
    /// memory. Construct the stores from [`LocalSnapshotter::live_dirs`] *after*
    /// this returns. If stores happen to be attached, the apply gate is moved to
    /// the restored offset as well, so a writer built on that gate resumes in
    /// the right place.
    ///
    /// `Ok(None)` means there is no snapshot: a cold start, which replays the
    /// whole log from offset 0.
    fn restore_latest(&self) -> Result<Option<Checkpoint>> {
        let Some(id) = self.oldest_first()?.pop() else {
            tracing::info!("no snapshot to restore; starting from an empty index");
            return Ok(None);
        };

        let (dir, scratch) = match self.backend.local_path(&id) {
            Some(p) => (p, None),
            None => {
                let p = self.work_dir.join(&id);
                self.backend.fetch(&id, &p)?;
                (p.clone(), Some(p))
            }
        };

        let checkpoint = read_checkpoint(&dir)?;

        // Hold every gate if there are writers, so a restore cannot interleave
        // with event application. At boot there are none and this is a no-op.
        let mut guards: Vec<_> = self
            .stores
            .as_ref()
            .map(|s| s.gates.iter().map(|g| g.lock()).collect())
            .unwrap_or_default();

        // All three together, or the restored state is not a single instant.
        fsutil::replace_dir(&self.live.index, &dir.join("index"))?;
        fsutil::replace_dir(&self.live.counters, &dir.join("counters"))?;
        fsutil::replace_dir(&self.live.docs, &dir.join("docs"))?;

        if let Some(stores) = self.stores.as_ref() {
            for (guard, gate) in guards.iter_mut().zip(stores.gates.iter()) {
                if let Some(offset) = checkpoint.offsets.get(gate.source()) {
                    guard.restore_to(*offset);
                }
            }
        }
        drop(guards);

        if let Some(p) = scratch {
            let _ = std::fs::remove_dir_all(p);
        }
        *self.last.lock() = Some(checkpoint.clone());
        tracing::info!(id = %id, offsets = ?checkpoint.offsets, "snapshot restored");
        Ok(Some(checkpoint))
    }

    fn list(&self) -> Result<Vec<String>> {
        self.oldest_first()
    }
}

fn read_checkpoint(dir: &Path) -> Result<Checkpoint> {
    let path = dir.join(CHECKPOINT_FILE);
    let bytes = std::fs::read(&path)
        .map_err(|e| WagonError::Storage(format!("snapshot checkpoint {}: {e}", path.display())))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| WagonError::Storage(format!("snapshot checkpoint {}: {e}", path.display())))
}

/// `snap-00000000000000000007-1700000000000` -> 7
fn parse_seq(id: &str) -> Option<u64> {
    let rest = id.strip_prefix("snap-")?;
    let seq = rest.split('-').next()?;
    seq.parse().ok()
}

/// Convenience: the offset to resume a given log at, from a restored checkpoint.
pub fn resume_offset(checkpoint: Option<&Checkpoint>, source: &str) -> LogOffset {
    checkpoint
        .and_then(|c| c.offsets.get(source).copied())
        .unwrap_or(0)
}

/// Takes a snapshot every `interval` on a background thread.
///
/// Shutdown is explicit and clean: [`SnapshotScheduler::shutdown`] wakes the
/// thread immediately rather than waiting out the interval, optionally takes a
/// final snapshot, and joins. `Drop` does the same without the final snapshot,
/// so a dropped scheduler never leaves a thread running.
pub struct SnapshotScheduler {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SnapshotScheduler {
    pub fn start(snapshotter: Arc<LocalSnapshotter>, interval: Duration) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("wagon-snapshot".into())
            .spawn(move || loop {
                {
                    let (lock, cv) = &*thread_stop;
                    let mut stopped = lock.lock();
                    if !*stopped {
                        cv.wait_for(&mut stopped, interval);
                    }
                    if *stopped {
                        return;
                    }
                }
                // A failed snapshot is logged and retried on the next tick: the
                // previous snapshot is still intact, so the only cost of a
                // failure is a longer replay after a crash.
                if let Err(e) = snapshotter.snapshot_now() {
                    tracing::error!(error = %e, "scheduled snapshot failed");
                }
            })
            .map_err(|e| tracing::error!(error = %e, "could not start the snapshot thread"))
            .ok();
        SnapshotScheduler { stop, handle }
    }

    /// Stop the thread. With `final_snapshot`, take one more first — worth it on
    /// a planned shutdown, because it is the difference between replaying
    /// seconds of log on the next boot and replaying a whole interval of it.
    pub fn shutdown(mut self, snapshotter: Option<&LocalSnapshotter>) -> Result<()> {
        self.signal();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if let Some(s) = snapshotter {
            s.snapshot_now()?;
        }
        Ok(())
    }

    fn signal(&self) {
        let (lock, cv) = &*self.stop;
        *lock.lock() = true;
        cv.notify_all();
    }
}

impl Drop for SnapshotScheduler {
    fn drop(&mut self) {
        self.signal();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests;
