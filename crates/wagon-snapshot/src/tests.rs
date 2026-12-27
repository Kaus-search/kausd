use super::*;
use std::collections::BTreeMap;
use wagon_core::schema::{CounterDef, CounterType};
use wagon_core::{CounterOp, Document, Value, WriteEvent, WriteOp};
use wagon_counters::MemCounterStore;
use wagon_ingest::testing::{RecordingIndex, TestDocs};
use wagon_ingest::{EventSource, Wal, WalConfig, WalSource, Writer, WriterConfig};

fn counter_defs() -> Vec<CounterDef> {
    vec![
        CounterDef {
            name: "likes".into(),
            ctype: CounterType::I64,
            default: Some(0.0),
        },
        CounterDef {
            name: "views".into(),
            ctype: CounterType::I64,
            default: Some(0.0),
        },
    ]
}

fn dir_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

/// One booted index: the three stores, a writer, and a snapshotter wired to
/// both. Mirrors what `wagon-server` will do on startup.
struct Booted {
    index: Arc<RecordingIndex>,
    counters: Arc<MemCounterStore>,
    docs: Arc<TestDocs>,
    writer: Arc<Writer>,
    snapshotter: Arc<LocalSnapshotter>,
}

impl Booted {
    /// Build the stores from whatever is in `live` (empty on a cold start) and
    /// resume the writer at `resume_from`.
    fn boot(snap_root: &Path, live: LiveDirs, resume_from: LogOffset) -> Booted {
        let index = Arc::new(RecordingIndex::restore(&live.index).unwrap());
        let counters = Arc::new(if dir_has_files(&live.counters) {
            <MemCounterStore as CounterStore>::restore(&live.counters).unwrap()
        } else {
            MemCounterStore::new(counter_defs()).unwrap()
        });
        let docs = Arc::new(TestDocs::restore(&live.docs).unwrap());

        let writer = Arc::new(Writer::new(
            WriterConfig {
                index_name: "posts".into(),
                source_name: "wal".into(),
                commit_interval: Duration::from_millis(0),
                resume_from,
            },
            Arc::clone(&index) as Arc<dyn IndexSink>,
            Arc::clone(&counters) as Arc<dyn CounterStore>,
            Arc::clone(&docs) as Arc<dyn DocStore>,
        ));

        let snapshotter = Arc::new(
            LocalSnapshotter::new(snap_root, live, 3)
                .unwrap()
                .with_stores(SnapshotStores {
                    index: Arc::clone(&index) as Arc<dyn IndexSink>,
                    counters: Arc::clone(&counters) as Arc<dyn CounterStore>,
                    docs: Arc::clone(&docs) as Arc<dyn DocStore>,
                    gates: vec![writer.gate()],
                }),
        );
        Booted {
            index,
            counters,
            docs,
            writer,
            snapshotter,
        }
    }

    /// Everything a reader could observe, in one comparable value.
    fn observable(&self) -> Observable {
        let mut counters = BTreeMap::new();
        for id in self.index.docs().keys() {
            counters.insert(format!("{id}.likes"), self.counters.get(id, "likes"));
            counters.insert(format!("{id}.views"), self.counters.get(id, "views"));
        }
        let mut docs = BTreeMap::new();
        for i in 0..40 {
            let id = format!("k{i}");
            if let Some(v) = self.docs.get(&id).unwrap() {
                docs.insert(id, v);
            }
        }
        Observable {
            index: self.index.docs(),
            counters,
            docs,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Observable {
    index: BTreeMap<String, BTreeMap<String, Value>>,
    counters: BTreeMap<String, Value>,
    docs: BTreeMap<String, (u64, serde_json::Value)>,
}

/// A deterministic workload: documents, lots of counter increments (the ops
/// that double-count if replay goes wrong), and versioned doc-store writes.
fn workload(n: u64) -> Vec<WriteEvent> {
    let mut events = Vec::new();
    for i in 0..n {
        let doc = (i % 4).to_string();
        let op = match i % 4 {
            0 => WriteOp::Index {
                doc: Document::new(format!("d{doc}")).with("title", Value::Str(format!("t{i}"))),
                if_version: None,
            },
            1 => WriteOp::Counters {
                id: format!("d{}", (i - 1) % 4),
                ops: vec![
                    CounterOp::Incr {
                        name: "likes".into(),
                        by: 1.0,
                    },
                    CounterOp::Incr {
                        name: "views".into(),
                        by: 5.0,
                    },
                ],
            },
            2 => WriteOp::DocPut {
                id: format!("k{}", i % 7),
                value: serde_json::json!({ "n": i }),
                if_version: None,
            },
            _ => WriteOp::Counters {
                id: "d0".into(),
                ops: vec![CounterOp::Incr {
                    name: "likes".into(),
                    by: 2.0,
                }],
            },
        };
        events.push(WriteEvent {
            offset: 0,
            index: "posts".into(),
            ts: i as i64,
            op,
            epoch: Default::default(),
        });
    }
    events
}

fn fill_wal(dir: &Path, events: &mut [WriteEvent]) -> Arc<Wal> {
    let wal = Arc::new(Wal::open(dir, WalConfig::default()).unwrap());
    wal.append_batch(events).unwrap();
    wal.sync().unwrap();
    wal
}

#[test]
fn round_trips_all_three_stores_and_the_checkpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let live = LiveDirs::under(tmp.path().join("live"));
    let sys = Booted::boot(&tmp.path().join("snapshots"), live.clone(), 0);

    let mut events = workload(24);
    let wal = fill_wal(&tmp.path().join("wal"), &mut events);
    let mut source = WalSource::new("wal", Arc::clone(&wal)).without_truncation();
    sys.writer.drain(&mut source).unwrap();

    let before = sys.observable();
    assert_eq!(
        sys.snapshotter.last_checkpoint(),
        None,
        "24 events applied is not a snapshot"
    );
    let id = sys.snapshotter.snapshot_now().unwrap();
    assert_eq!(sys.snapshotter.list().unwrap(), vec![id.clone()]);

    // The checkpoint stored with the snapshot is the writer's offset at the
    // instant the stores were frozen, not a stale one.
    let cp = sys.snapshotter.checkpoint_of(&id).unwrap();
    assert_eq!(cp.offsets.get("wal").copied(), Some(24));
    assert_eq!(
        cp.offsets.get("wal").copied(),
        Some(sys.writer.next_offset())
    );
    assert!(cp.taken_at > 0);
    assert_eq!(sys.snapshotter.last_checkpoint(), Some(cp.clone()));

    // Throw everything away and restore into fresh stores.
    drop(sys);
    let restorer = LocalSnapshotter::new(tmp.path().join("snapshots"), live.clone(), 3).unwrap();
    let restored_cp = restorer
        .restore_latest()
        .unwrap()
        .expect("a snapshot exists");
    assert_eq!(restored_cp, cp);
    assert_eq!(
        restorer.last_checkpoint(),
        Some(cp),
        "a restart must still know when the snapshot was taken"
    );

    let after = Booted::boot(
        &tmp.path().join("snapshots"),
        live,
        resume_offset(Some(&restored_cp), "wal"),
    );
    assert_eq!(
        after.observable(),
        before,
        "all three stores must come back identical"
    );
    assert_eq!(
        after.writer.next_offset(),
        24,
        "and the writer resumes where it left off"
    );
}

#[test]
fn no_snapshot_means_a_cold_start_not_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let s = LocalSnapshotter::new(
        tmp.path().join("snapshots"),
        LiveDirs::under(tmp.path().join("live")),
        3,
    )
    .unwrap();
    assert_eq!(s.restore_latest().unwrap(), None);
    assert!(s.list().unwrap().is_empty());
    assert_eq!(resume_offset(None, "wal"), 0);
}

#[test]
fn snapshotting_without_stores_is_refused_not_faked() {
    let tmp = tempfile::tempdir().unwrap();
    let s = LocalSnapshotter::new(
        tmp.path().join("snapshots"),
        LiveDirs::under(tmp.path().join("live")),
        3,
    )
    .unwrap();
    let err = s.snapshot_now().unwrap_err();
    assert!(format!("{err}").contains("no stores attached"), "{err}");
    assert!(
        s.list().unwrap().is_empty(),
        "a failed snapshot must leave nothing behind"
    );
}

#[test]
fn a_crash_before_the_rename_leaves_the_previous_snapshot_usable() {
    let tmp = tempfile::tempdir().unwrap();
    let snap_root = tmp.path().join("snapshots");
    let live = LiveDirs::under(tmp.path().join("live"));
    let sys = Booted::boot(&snap_root, live.clone(), 0);

    let mut events = workload(12);
    let wal = fill_wal(&tmp.path().join("wal"), &mut events);
    let mut source = WalSource::new("wal", Arc::clone(&wal)).without_truncation();
    sys.writer.drain(&mut source).unwrap();

    let good = sys.snapshotter.snapshot_now().unwrap();
    let good_state = sys.observable();
    let good_cp = sys.snapshotter.checkpoint_of(&good).unwrap();

    // Apply more events, then simulate a crash in the middle of the next
    // snapshot: a staging directory exists, half-populated, and the process
    // dies before the rename that would publish it.
    let mut more = workload(8);
    for (i, e) in more.iter_mut().enumerate() {
        e.ts = 1000 + i as i64;
    }
    wal.append_batch(&mut more).unwrap();
    sys.writer.drain(&mut source).unwrap();
    assert_ne!(
        sys.observable(),
        good_state,
        "the live stores have moved on"
    );

    let doomed = snap_root.join(format!(
        "{STAGING_PREFIX}snap-00000000000000000002-9999999999999"
    ));
    std::fs::create_dir_all(doomed.join("counters")).unwrap();
    std::fs::write(
        doomed.join("counters/counters.bin"),
        b"half-written garbage",
    )
    .unwrap();

    // The interrupted snapshot is invisible: it is not listed, and the newest
    // snapshot is still the good one.
    assert_eq!(sys.snapshotter.list().unwrap(), vec![good.clone()]);
    drop(sys);

    let restorer = LocalSnapshotter::new(&snap_root, live.clone(), 3).unwrap();
    let cp = restorer.restore_latest().unwrap().unwrap();
    assert_eq!(cp, good_cp);
    let after = Booted::boot(&snap_root, live, resume_offset(Some(&cp), "wal"));
    assert_eq!(
        after.observable(),
        good_state,
        "restored from the last complete snapshot"
    );

    // And the abandoned staging directory gets swept up rather than lingering.
    assert!(doomed.exists());
    after.snapshotter.prune().unwrap();
    assert!(!doomed.exists());
}

#[test]
fn a_directory_without_a_checkpoint_is_not_a_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let snap_root = tmp.path().join("snapshots");
    std::fs::create_dir_all(snap_root.join("snap-00000000000000000009-1700000000000/index"))
        .unwrap();
    let s = LocalSnapshotter::new(&snap_root, LiveDirs::under(tmp.path().join("live")), 3).unwrap();
    assert!(s.list().unwrap().is_empty());
    assert_eq!(s.restore_latest().unwrap(), None);
}

#[test]
fn retention_keeps_the_newest_and_deletes_the_rest() {
    let tmp = tempfile::tempdir().unwrap();
    let snap_root = tmp.path().join("snapshots");
    let live = LiveDirs::under(tmp.path().join("live"));

    let index = Arc::new(RecordingIndex::default());
    let counters = Arc::new(MemCounterStore::new(counter_defs()).unwrap());
    let docs = Arc::new(TestDocs::default());
    let writer = Writer::new(
        WriterConfig {
            index_name: "posts".into(),
            source_name: "wal".into(),
            commit_interval: Duration::from_millis(0),
            resume_from: 0,
        },
        Arc::clone(&index) as Arc<dyn IndexSink>,
        Arc::clone(&counters) as Arc<dyn CounterStore>,
        Arc::clone(&docs) as Arc<dyn DocStore>,
    );
    let s = LocalSnapshotter::new(&snap_root, live, 2)
        .unwrap()
        .with_stores(SnapshotStores {
            index: Arc::clone(&index) as Arc<dyn IndexSink>,
            counters: Arc::clone(&counters) as Arc<dyn CounterStore>,
            docs: Arc::clone(&docs) as Arc<dyn DocStore>,
            gates: vec![writer.gate()],
        });

    let mut ids = Vec::new();
    for i in 0..5u64 {
        writer
            .apply(&WriteEvent {
                offset: i,
                index: "posts".into(),
                ts: 0,
                op: WriteOp::Index {
                    doc: Document::new(format!("d{i}")),
                    if_version: None,
                },
                epoch: Default::default(),
            })
            .unwrap();
        ids.push(s.snapshot_now().unwrap());
    }

    let kept = s.list().unwrap();
    assert_eq!(kept.len(), 2, "retain = 2");
    assert_eq!(
        kept,
        ids[3..].to_vec(),
        "the two newest survive, by sequence order"
    );
    for gone in &ids[..3] {
        assert!(
            !snap_root.join(gone).exists(),
            "{gone} should have been pruned"
        );
    }

    // Sequence numbers keep climbing after a prune, so ids never sort wrongly.
    let latest = s.restore_latest().unwrap().unwrap();
    assert_eq!(latest.offsets.get("wal").copied(), Some(5));
    assert_eq!(s.taken(), 5);
}

#[test]
fn retention_never_drops_to_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let s = LocalSnapshotter::new(
        tmp.path().join("snapshots"),
        LiveDirs::under(tmp.path().join("live")),
        0,
    )
    .unwrap();
    // retain is clamped to 1: a snapshotter that deletes the snapshot it just
    // took is worse than useless.
    assert_eq!(s.prune().unwrap(), 0);
}

#[test]
fn scheduler_takes_snapshots_and_shuts_down_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let live = LiveDirs::under(tmp.path().join("live"));
    let sys = Booted::boot(&tmp.path().join("snapshots"), live, 0);
    sys.writer
        .apply(&WriteEvent {
            offset: 0,
            index: "posts".into(),
            ts: 0,
            op: WriteOp::Index {
                doc: Document::new("d0"),
                if_version: None,
            },
            epoch: Default::default(),
        })
        .unwrap();

    let scheduler =
        SnapshotScheduler::start(Arc::clone(&sys.snapshotter), Duration::from_millis(15));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sys.snapshotter.taken() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        sys.snapshotter.taken() >= 2,
        "the scheduler should have ticked"
    );

    scheduler.shutdown(Some(&sys.snapshotter)).unwrap();
    let after_shutdown = sys.snapshotter.taken();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        sys.snapshotter.taken(),
        after_shutdown,
        "no snapshots after shutdown: the thread is really gone"
    );
    assert!(!sys.snapshotter.list().unwrap().is_empty());
}

/// The whole point, end to end: a run that crashed, restored and replayed must
/// be indistinguishable from a run that never stopped.
#[test]
fn restart_from_snapshot_plus_wal_tail_matches_a_run_that_never_restarted() {
    let tmp = tempfile::tempdir().unwrap();
    let mut events = workload(40);

    // --- the control: one process, no interruption ------------------------
    let control_root = tmp.path().join("control");
    let control_live = LiveDirs::under(control_root.join("live"));
    let control_wal = fill_wal(&control_root.join("wal"), &mut events);
    let control = Booted::boot(&control_root.join("snapshots"), control_live, 0);
    let mut control_source = WalSource::new("wal", Arc::clone(&control_wal)).without_truncation();
    control.writer.drain(&mut control_source).unwrap();
    let expected = control.observable();

    // --- the subject: snapshot, crash, restore, replay the tail -----------
    let sub_root = tmp.path().join("subject");
    let sub_live = LiveDirs::under(sub_root.join("live"));
    let sub_snaps = sub_root.join("snapshots");
    let wal = fill_wal(&sub_root.join("wal"), &mut events.clone());

    let first = Booted::boot(&sub_snaps, sub_live.clone(), 0);
    let mut source = WalSource::new("wal", Arc::clone(&wal)).without_truncation();

    // Apply the first 23 events, then snapshot.
    let head: Vec<WriteEvent> = source.next_batch(23).unwrap();
    assert_eq!(head.len(), 23);
    first.writer.apply_batch(&head).unwrap();
    first.writer.commit_now().unwrap();
    let snap_id = first.snapshotter.snapshot_now().unwrap();

    // Apply a few more events *after* the snapshot. These are durable only in
    // the WAL, so they are exactly what replay has to recover.
    let tail_head: Vec<WriteEvent> = source.next_batch(9).unwrap();
    first.writer.apply_batch(&tail_head).unwrap();
    first.writer.commit_now().unwrap();
    assert_eq!(first.writer.next_offset(), 32);

    // Crash: every store's in-memory state is lost, and the live directories
    // hold whatever happened to have been written, which is not a consistent
    // state and is why restore replaces them outright.
    drop(first);
    drop(source);

    let checkpoint = {
        let restorer = LocalSnapshotter::new(&sub_snaps, sub_live.clone(), 3).unwrap();
        restorer
            .restore_latest()
            .unwrap()
            .expect("the snapshot is there")
    };
    assert_eq!(checkpoint.offsets.get("wal").copied(), Some(23));
    assert_eq!(
        checkpoint,
        LocalSnapshotter::new(&sub_snaps, sub_live.clone(), 3)
            .unwrap()
            .checkpoint_of(&snap_id)
            .unwrap()
    );

    let resume = resume_offset(Some(&checkpoint), "wal");
    let second = Booted::boot(&sub_snaps, sub_live, resume);

    // Replay from offset 0 on purpose: the offset fence must drop everything
    // the snapshot already contains, including the nine events that were
    // applied after it and are about to be applied again from the log.
    let mut replay = WalSource::new("wal", Arc::clone(&wal)).without_truncation();
    replay.seek(0).unwrap();
    second.writer.drain(&mut replay).unwrap();

    assert_eq!(second.writer.next_offset(), 40);
    assert_eq!(
        second.writer.stats().skipped,
        23,
        "the snapshot's events were dropped"
    );
    assert_eq!(
        second.writer.stats().applied,
        17,
        "only 23..40 were applied"
    );
    assert_eq!(
        second.observable(),
        expected,
        "a restored-and-replayed run must be indistinguishable from an uninterrupted one"
    );

    // Replaying the whole log a second time still changes nothing.
    replay.seek(0).unwrap();
    second.writer.drain(&mut replay).unwrap();
    assert_eq!(
        second.observable(),
        expected,
        "replay is idempotent, repeatedly"
    );
}

#[test]
fn wal_segments_are_truncated_once_a_snapshot_covers_them() {
    let tmp = tempfile::tempdir().unwrap();
    let live = LiveDirs::under(tmp.path().join("live"));
    let sys = Booted::boot(&tmp.path().join("snapshots"), live, 0);

    let mut events = workload(120);
    let wal = Arc::new(
        Wal::open(
            tmp.path().join("wal"),
            WalConfig {
                segment_max_bytes: 600,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    wal.append_batch(&mut events).unwrap();
    let before = wal.segments().len();
    assert!(before > 2, "segments: {before}");

    let mut source = WalSource::new("wal", Arc::clone(&wal));
    sys.writer.drain(&mut source).unwrap();

    // Applying and committing is not enough. Until a snapshot exists there is
    // nothing to replay *from*, so the whole log has to be kept.
    assert_eq!(sys.writer.durable_next(), 0);
    assert_eq!(
        wal.segments().len(),
        before,
        "committed is not the same as recoverable"
    );

    sys.snapshotter.snapshot_now().unwrap();
    assert_eq!(sys.writer.durable_next(), 120);
    sys.writer.release_log(&mut source).unwrap();

    assert!(
        wal.segments().len() < before,
        "superseded segments should be gone"
    );
    assert_eq!(
        wal.next_offset(),
        120,
        "truncation never rewinds the offset"
    );
    // What survives still reaches back to the snapshot's offset, so a restore
    // can replay forward from it.
    assert!(wal.segments()[0] <= 120);
}
