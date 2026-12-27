//! Does a sync policy actually call `fsync`?
//!
//! Yes, and it is assertable without restructuring anything: every fsync
//! `wagon-ingest` issues goes through `fsutil::sync_file_data`,
//! `fsutil::sync_file_all` or `fsutil::fsync_dir`, and each of those bumps a
//! process-global counter. A test takes a delta around the call it cares
//! about.
//!
//! **What that proves, exactly:** the program called `fsync`. Nothing here
//! says the drive flushed its write cache instead of acknowledging the call
//! from volatile memory, and nothing in this repository does. "An
//! acknowledged write survives a power cut" still rests on the disk telling
//! the truth.
//!
//! These tests live in a test binary of their own because the counters are
//! process-global: any other test in the same binary that touches a WAL would
//! add to the count while these are reading it. Within this binary a mutex
//! keeps them from running beside each other.
//!
//! The flag-to-policy hop (`--wal-sync always` -> `SyncPolicy::EveryWrite`)
//! lives in `wagon-server/src/wal.rs` and is covered by that crate's config
//! tests; these start from the policy.

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use wagon_core::{Document, Value, WriteEvent, WriteOp};
use wagon_ingest::fsutil;
use wagon_ingest::{SyncPolicy, Wal, WalConfig};

static FSYNC_TESTS: Mutex<()> = Mutex::new(());

/// Serialise against the other tests here. A failing test poisons the mutex;
/// that must not turn one failure into five.
fn exclusive() -> MutexGuard<'static, ()> {
    FSYNC_TESTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn event(id: &str) -> WriteEvent {
    WriteEvent {
        offset: 0,
        index: "posts".into(),
        ts: 1_700_000_000_000,
        op: WriteOp::Index {
            doc: Document::new(id).with("title", Value::Str(format!("doc {id}"))),
            if_version: None,
        },
        epoch: Default::default(),
    }
}

#[test]
fn every_write_policy_calls_fsync_once_per_append() {
    let _guard = exclusive();
    let tmp = tempfile::tempdir().unwrap();
    let wal = Wal::open(
        tmp.path(),
        WalConfig {
            sync: SyncPolicy::EveryWrite,
            ..Default::default()
        },
    )
    .unwrap();

    let before = fsutil::fsync_file_count();
    for i in 0..5 {
        wal.append(&mut event(&format!("d{i}"))).unwrap();
    }
    assert_eq!(
        fsutil::fsync_file_count() - before,
        5,
        "EveryWrite must issue exactly one fsync per append"
    );
}

#[test]
fn every_write_policy_amortises_one_fsync_over_a_batch() {
    let _guard = exclusive();
    let tmp = tempfile::tempdir().unwrap();
    let wal = Wal::open(
        tmp.path(),
        WalConfig {
            sync: SyncPolicy::EveryWrite,
            ..Default::default()
        },
    )
    .unwrap();

    let mut batch: Vec<WriteEvent> = (0..50).map(|i| event(&format!("b{i}"))).collect();
    let before = fsutil::fsync_file_count();
    wal.append_batch(&mut batch).unwrap();
    assert_eq!(
        fsutil::fsync_file_count() - before,
        1,
        "group commit: fifty events, one device flush"
    );
}

#[test]
fn never_policy_does_not_fsync_on_the_append_path() {
    let _guard = exclusive();
    let tmp = tempfile::tempdir().unwrap();
    let wal = Wal::open(
        tmp.path(),
        WalConfig {
            sync: SyncPolicy::Never,
            ..Default::default()
        },
    )
    .unwrap();

    let before = fsutil::fsync_file_count();
    for i in 0..5 {
        wal.append(&mut event(&format!("d{i}"))).unwrap();
    }
    assert_eq!(
        fsutil::fsync_file_count() - before,
        0,
        "Never must not fsync -- that is the whole of the policy"
    );
    // ...but an explicit sync still forces one, which is what a checkpoint uses.
    wal.sync().unwrap();
    assert_eq!(fsutil::fsync_file_count() - before, 1);
}

#[test]
fn interval_policy_does_not_fsync_per_append() {
    let _guard = exclusive();
    let tmp = tempfile::tempdir().unwrap();
    // An interval long enough that neither the append path nor the background
    // flusher can reach it inside the test.
    let wal = Wal::open(
        tmp.path(),
        WalConfig {
            sync: SyncPolicy::Interval(Duration::from_secs(3600)),
            ..Default::default()
        },
    )
    .unwrap();

    let before = fsutil::fsync_file_count();
    for i in 0..5 {
        wal.append(&mut event(&format!("d{i}"))).unwrap();
    }
    assert_eq!(
        fsutil::fsync_file_count() - before,
        0,
        "Interval must not pay a device flush per append"
    );
    wal.sync().unwrap();
    assert_eq!(fsutil::fsync_file_count() - before, 1);
}

#[test]
fn opening_a_log_fsyncs_its_directory() {
    // Not decoration: a segment file created but not reachable through a
    // synced directory entry is a file a power cut can lose whole.
    let _guard = exclusive();
    let tmp = tempfile::tempdir().unwrap();
    let before = fsutil::fsync_dir_count();
    let _wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert!(fsutil::fsync_dir_count() > before);
}
