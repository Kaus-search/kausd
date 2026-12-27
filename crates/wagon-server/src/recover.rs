//! Recovery for `--engine mem`: schemas, then the latest snapshot, then the
//! WAL tail.
//!
//! The order is the whole point of the design. Schemas first, because index
//! creation is not an event on the log. Then the newest snapshot, which carries
//! all three stores and the log offsets they were consistent with. Then every
//! log record at or after that offset, so nothing written after the snapshot is
//! lost. Readiness flips only when this returns.
//!
//! `--engine tantivy` does the same three steps per index inside
//! `wagon_api::TantivyEngine::open`, with `wagon_snapshot::LocalSnapshotter`
//! restoring the stores and `wagon_ingest::Writer` replaying the tail. This file
//! exists because `MemEngine` keeps its own JSON dump format, which is a
//! different thing to restore.

use crate::wal::ServerWal;
use std::path::{Path, PathBuf};
use wagon_api::{Engine, MemEngine};
use wagon_core::event::Checkpoint;
use wagon_core::{LogOffset, Result};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovered {
    pub snapshot: Option<String>,
    pub resumed_from: LogOffset,
    pub replayed: u64,
    pub skipped: u64,
    pub indices: usize,
}

impl From<wagon_api::Recovered> for Recovered {
    fn from(r: wagon_api::Recovered) -> Self {
        Recovered {
            snapshot: (r.snapshots_restored > 0)
                .then(|| format!("{} snapshot(s)", r.snapshots_restored)),
            resumed_from: 0,
            replayed: r.replayed as u64,
            skipped: 0,
            indices: r.indices,
        }
    }
}

/// Newest snapshot directory under `data_dir/snapshots`, by the millisecond
/// stamp in its name.
pub fn latest_snapshot(data_dir: &Path) -> Option<PathBuf> {
    let root = data_dir.join("snapshots");
    let mut best: Option<(i64, PathBuf)> = None;
    for entry in std::fs::read_dir(root).ok()? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let stamp = name
            .strip_prefix("snapshot-")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(i64::MIN);
        if best.as_ref().map(|(b, _)| stamp > *b).unwrap_or(true) {
            best = Some((stamp, path));
        }
    }
    best.map(|(_, p)| p)
}

/// Bring the engine up to date. Nothing serves traffic until this returns.
pub fn recover(engine: &MemEngine, wal: &ServerWal, data_dir: &Path) -> Result<Recovered> {
    let mut out = Recovered {
        indices: engine.load_schemas(data_dir)?,
        ..Default::default()
    };
    tracing::info!(indices = out.indices, "loaded index schemas");

    let checkpoint: Checkpoint = match latest_snapshot(data_dir) {
        Some(dir) => {
            let cp = engine.restore_all(&dir)?;
            out.snapshot = dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());
            tracing::info!(snapshot = ?out.snapshot, "restored snapshot");
            cp
        }
        None => {
            tracing::info!("no snapshot to restore; replaying the whole log");
            Checkpoint::default()
        }
    };

    out.resumed_from = checkpoint.offsets.get("wal").copied().unwrap_or(0);
    for item in wal.inner().replay_from(out.resumed_from) {
        let event = item?;
        match engine.replay(&event) {
            Ok(()) => out.replayed += 1,
            Err(e) => {
                // An event for an index that no longer exists, or one the
                // snapshot already contains in a conflicting state. Skipping is
                // right: the log is longer-lived than any one index.
                tracing::warn!(
                    offset = event.offset,
                    index = %event.index,
                    error = %e,
                    "skipping WAL record during replay"
                );
                out.skipped += 1;
            }
        }
    }

    engine.commit_all();
    out.indices = engine.list_indices()?.len();
    tracing::info!(
        resumed_from = out.resumed_from,
        replayed = out.replayed,
        skipped = out.skipped,
        indices = out.indices,
        "recovery complete"
    );
    Ok(out)
}
