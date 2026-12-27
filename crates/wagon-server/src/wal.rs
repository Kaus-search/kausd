//! The write-ahead log for `--engine mem`.
//!
//! This file used to hold a hand-rolled newline-delimited log, standing in for
//! `wagon-ingest` while it was being built. It is now a thin adapter: the log is
//! [`wagon_ingest::Wal`] — segmented, CRC-checked, with a configurable sync
//! policy and a recovery path that discards a torn tail — and the only thing
//! left here is the [`WriteLog`] implementation `MemEngine` writes through.
//!
//! `--engine tantivy` does not come through here at all: `TantivyEngine` owns a
//! `Wal` and a `wagon_ingest::Writer` per index, which is where the log belongs
//! once there is a real writer to pair it with.

use crate::config::WalSync;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use wagon_api::WriteLog;
use wagon_core::{LogOffset, Result, WriteEvent};
use wagon_ingest::{SyncPolicy, Wal, WalConfig};

/// How often `SyncPolicy::Interval` reaches the disk. The server's commit timer
/// also calls `sync` explicitly, so this is a floor, not the only fsync.
const SYNC_INTERVAL: Duration = Duration::from_millis(200);

impl From<WalSync> for SyncPolicy {
    fn from(s: WalSync) -> SyncPolicy {
        match s {
            WalSync::Always => SyncPolicy::EveryWrite,
            WalSync::Interval => SyncPolicy::Interval(SYNC_INTERVAL),
            WalSync::Never => SyncPolicy::Never,
        }
    }
}

/// `wagon_ingest::Wal` behind the `WriteLog` trait `wagon-api` writes through.
pub struct ServerWal {
    wal: Arc<Wal>,
}

impl ServerWal {
    /// Open or create the log under `dir/wal`.
    pub fn open(dir: &Path, sync: WalSync, segment_bytes: u64) -> Result<Self> {
        let wal = Wal::open(
            dir.join("wal"),
            WalConfig {
                sync: sync.into(),
                segment_max_bytes: segment_bytes,
            },
        )?;
        Ok(ServerWal { wal: Arc::new(wal) })
    }

    pub fn inner(&self) -> &Arc<Wal> {
        &self.wal
    }
}

impl WriteLog for ServerWal {
    fn append(&self, event: &mut WriteEvent) -> Result<LogOffset> {
        self.wal.append(event)
    }

    fn next_offset(&self) -> LogOffset {
        self.wal.next_offset()
    }

    fn sync(&self) -> Result<()> {
        self.wal.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wagon_core::{Document, WriteOp};

    fn event(id: &str) -> WriteEvent {
        WriteEvent {
            offset: 0,
            index: "posts".into(),
            ts: 0,
            op: WriteOp::Index {
                doc: Document::new(id),
                if_version: None,
            },
            epoch: Default::default(),
        }
    }

    #[test]
    fn appends_assign_offsets_and_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let wal = ServerWal::open(
            dir.path(),
            WalSync::Never,
            wagon_ingest::DEFAULT_SEGMENT_MAX_BYTES,
        )
        .unwrap();
        let mut a = event("1");
        let mut b = event("2");
        assert_eq!(wal.append(&mut a).unwrap(), 0);
        assert_eq!(wal.append(&mut b).unwrap(), 1);
        assert_eq!(a.offset, 0);
        WriteLog::sync(&wal).unwrap();
        drop(wal);

        let wal = ServerWal::open(
            dir.path(),
            WalSync::Never,
            wagon_ingest::DEFAULT_SEGMENT_MAX_BYTES,
        )
        .unwrap();
        assert_eq!(wal.next_offset(), 2);
        let replayed: Vec<WriteEvent> = wal
            .inner()
            .replay_from(0)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed[1].offset, 1);
    }
}
