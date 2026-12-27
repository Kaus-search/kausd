use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

fn id(s: &str) -> DocId {
    s.to_string()
}

// --------------------------------------------------------------------------
// versions
// --------------------------------------------------------------------------

#[test]
fn first_write_is_version_one_and_every_write_increments() {
    let s = MemDocStore::new();
    let d = id("doc1");
    assert_eq!(s.put(&d, json!({"n": 1}), None).unwrap(), 1);
    assert_eq!(s.put(&d, json!({"n": 2}), None).unwrap(), 2);
    assert_eq!(s.put(&d, json!({"n": 3}), None).unwrap(), 3);
    assert_eq!(s.get(&d).unwrap(), Some((3, json!({"n": 3}))));
    assert_eq!(s.version(&d), 3);
}

#[test]
fn reads_are_immediately_consistent() {
    let s = MemDocStore::new();
    let d = id("doc1");
    let v = s.put(&d, json!({"hello": "world"}), None).unwrap();
    // No commit, no refresh: the write is visible on the very next read.
    assert_eq!(s.get(&d).unwrap(), Some((v, json!({"hello": "world"}))));
}

#[test]
fn get_of_a_missing_document_is_none_not_an_error() {
    let s = MemDocStore::new();
    assert_eq!(s.get(&id("nope")).unwrap(), None);
    assert_eq!(s.version(&id("nope")), 0);
    assert!(!s.contains(&id("nope")));
}

// --------------------------------------------------------------------------
// create-if-absent
// --------------------------------------------------------------------------

#[test]
fn create_if_absent_succeeds_once_then_conflicts() {
    let s = MemDocStore::new();
    let d = id("doc1");
    assert_eq!(s.put(&d, json!({"a": 1}), Some(0)).unwrap(), 1);

    let err = s.put(&d, json!({"a": 2}), Some(0)).unwrap_err();
    match &err {
        WagonError::AlreadyExists(got) => assert_eq!(got, "doc1"),
        other => panic!("expected AlreadyExists, got {other:?}"),
    }
    assert_eq!(err.status_code(), 409);
    // The failed create left the document untouched.
    assert_eq!(s.get(&d).unwrap(), Some((1, json!({"a": 1}))));
}

#[test]
fn create_if_absent_works_again_after_a_delete() {
    let s = MemDocStore::new();
    let d = id("doc1");
    s.put(&d, json!({"a": 1}), Some(0)).unwrap();
    assert!(s.delete(&d).unwrap());
    // Versions do not survive a delete: the id starts over at 1.
    assert_eq!(s.put(&d, json!({"a": 2}), Some(0)).unwrap(), 1);
}

// --------------------------------------------------------------------------
// compare-and-set
// --------------------------------------------------------------------------

#[test]
fn cas_on_the_current_version_succeeds() {
    let s = MemDocStore::new();
    let d = id("doc1");
    s.put(&d, json!({"n": 1}), None).unwrap();
    assert_eq!(s.put(&d, json!({"n": 2}), Some(1)).unwrap(), 2);
    assert_eq!(s.put(&d, json!({"n": 3}), Some(2)).unwrap(), 3);
    assert_eq!(s.get(&d).unwrap(), Some((3, json!({"n": 3}))));
}

#[test]
fn cas_on_a_stale_version_conflicts_with_expected_and_actual() {
    let s = MemDocStore::new();
    let d = id("doc1");
    s.put(&d, json!({"n": 1}), None).unwrap();
    s.put(&d, json!({"n": 2}), None).unwrap(); // now at version 2

    let err = s.put(&d, json!({"n": 9}), Some(1)).unwrap_err();
    match &err {
        WagonError::VersionConflict {
            id,
            expected,
            actual,
        } => {
            assert_eq!(id, "doc1");
            assert_eq!(*expected, 1);
            assert_eq!(*actual, 2);
        }
        other => panic!("expected VersionConflict, got {other:?}"),
    }
    assert_eq!(err.status_code(), 409);
    assert_eq!(
        s.get(&d).unwrap(),
        Some((2, json!({"n": 2}))),
        "a failed CAS must not write"
    );
}

#[test]
fn cas_against_an_absent_document_reports_actual_zero() {
    let s = MemDocStore::new();
    let d = id("ghost");
    let err = s.put(&d, json!({"n": 1}), Some(3)).unwrap_err();
    match &err {
        WagonError::VersionConflict {
            id,
            expected,
            actual,
        } => {
            assert_eq!(id, "ghost");
            assert_eq!(*expected, 3);
            assert_eq!(*actual, 0, "0 stands for absent");
        }
        other => panic!("expected VersionConflict, got {other:?}"),
    }
    assert_eq!(s.get(&d).unwrap(), None);
}

#[test]
fn upsert_ignores_the_version_entirely() {
    let s = MemDocStore::new();
    let d = id("doc1");
    assert_eq!(s.put(&d, json!(1), None).unwrap(), 1);
    assert_eq!(s.put(&d, json!(2), None).unwrap(), 2);
    assert_eq!(s.put(&d, json!(3), None).unwrap(), 3);
}

// --------------------------------------------------------------------------
// mget / delete / count
// --------------------------------------------------------------------------

#[test]
fn mget_preserves_input_order_and_holds_misses_in_place() {
    let s = MemDocStore::new();
    s.put(&id("a"), json!({"k": "a"}), None).unwrap();
    s.put(&id("c"), json!({"k": "c"}), None).unwrap();
    s.put(&id("c"), json!({"k": "c2"}), None).unwrap();

    let got = s
        .mget(&[id("c"), id("missing"), id("a"), id("missing"), id("c")])
        .unwrap();
    assert_eq!(got.len(), 5);
    assert_eq!(got[0], Some((2, json!({"k": "c2"}))));
    assert_eq!(got[1], None);
    assert_eq!(got[2], Some((1, json!({"k": "a"}))));
    assert_eq!(got[3], None);
    assert_eq!(got[4], Some((2, json!({"k": "c2"}))));

    assert_eq!(s.mget(&[]).unwrap().len(), 0);
}

#[test]
fn delete_reports_whether_the_document_existed() {
    let s = MemDocStore::new();
    let d = id("doc1");
    assert!(!s.delete(&d).unwrap(), "deleting a miss is false");
    s.put(&d, json!({}), None).unwrap();
    assert!(s.delete(&d).unwrap());
    assert!(!s.delete(&d).unwrap());
    assert_eq!(s.get(&d).unwrap(), None);
    assert_eq!(s.count(), 0);
}

#[test]
fn count_tracks_live_documents() {
    let s = MemDocStore::new();
    assert_eq!(s.count(), 0);
    assert!(s.is_empty());
    for i in 0..500 {
        s.put(&id(&format!("doc-{i}")), json!({ "i": i }), None)
            .unwrap();
    }
    assert_eq!(s.count(), 500);
    // Re-writing does not change the count.
    s.put(&id("doc-1"), json!({"i": 1}), None).unwrap();
    assert_eq!(s.count(), 500);
    s.delete(&id("doc-1")).unwrap();
    assert_eq!(s.count(), 499);
    s.clear();
    assert_eq!(s.count(), 0);
}

// --------------------------------------------------------------------------
// concurrency
// --------------------------------------------------------------------------

#[test]
fn concurrent_cas_on_one_id_has_exactly_one_winner() {
    let s = Arc::new(MemDocStore::new());
    let d = id("hot");
    s.put(&d, json!({"n": 0}), None).unwrap();

    let winners = AtomicUsize::new(0);
    let conflicts = AtomicUsize::new(0);
    let threads = 16;
    std::thread::scope(|scope| {
        for t in 0..threads {
            let s = Arc::clone(&s);
            let d = d.clone();
            let winners = &winners;
            let conflicts = &conflicts;
            scope.spawn(move || match s.put(&d, json!({ "by": t }), Some(1)) {
                Ok(v) => {
                    assert_eq!(v, 2);
                    winners.fetch_add(1, Ordering::Relaxed);
                }
                Err(WagonError::VersionConflict {
                    expected, actual, ..
                }) => {
                    assert_eq!(expected, 1);
                    assert_eq!(actual, 2, "the loser saw the winner's version");
                    conflicts.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => panic!("unexpected error: {e:?}"),
            });
        }
    });

    assert_eq!(winners.load(Ordering::Relaxed), 1, "exactly one CAS wins");
    assert_eq!(conflicts.load(Ordering::Relaxed), threads - 1);
    assert_eq!(s.version(&d), 2);
}

#[test]
fn concurrent_create_if_absent_has_exactly_one_winner() {
    let s = Arc::new(MemDocStore::new());
    let d = id("new");
    let winners = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for t in 0..16 {
            let s = Arc::clone(&s);
            let d = d.clone();
            let winners = &winners;
            scope.spawn(move || match s.put(&d, json!({ "by": t }), Some(0)) {
                Ok(v) => {
                    assert_eq!(v, 1);
                    winners.fetch_add(1, Ordering::Relaxed);
                }
                Err(WagonError::AlreadyExists(_)) => {}
                Err(e) => panic!("unexpected error: {e:?}"),
            });
        }
    });
    assert_eq!(winners.load(Ordering::Relaxed), 1);
    assert_eq!(s.count(), 1);
}

#[test]
fn concurrent_writers_on_different_ids() {
    let s = Arc::new(MemDocStore::new());
    let threads = 8;
    let per_thread = 200;
    std::thread::scope(|scope| {
        for t in 0..threads {
            let s = Arc::clone(&s);
            scope.spawn(move || {
                for n in 0..per_thread {
                    let d = id(&format!("t{t}-doc{n}"));
                    let v = s.put(&d, json!({ "t": t, "n": n }), Some(0)).unwrap();
                    assert_eq!(v, 1);
                    let v = s
                        .put(&d, json!({ "t": t, "n": n, "again": true }), Some(1))
                        .unwrap();
                    assert_eq!(v, 2);
                }
            });
        }
    });
    assert_eq!(s.count(), threads * per_thread);
    for t in 0..threads {
        for n in 0..per_thread {
            let d = id(&format!("t{t}-doc{n}"));
            let (v, body) = s.get(&d).unwrap().expect("written");
            assert_eq!(v, 2);
            assert_eq!(body["again"], json!(true));
        }
    }
}

#[test]
fn a_cas_retry_loop_always_converges() {
    let s = Arc::new(MemDocStore::new());
    let d = id("counter");
    s.put(&d, json!({"n": 0}), Some(0)).unwrap();
    let threads = 8;
    let bumps = 50;
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let s = Arc::clone(&s);
            let d = d.clone();
            scope.spawn(move || {
                for _ in 0..bumps {
                    loop {
                        let (v, body) = s.get(&d).unwrap().expect("exists");
                        let n = body["n"].as_i64().unwrap();
                        match s.put(&d, json!({ "n": n + 1 }), Some(v)) {
                            Ok(_) => break,
                            Err(WagonError::VersionConflict { .. }) => continue,
                            Err(e) => panic!("unexpected: {e:?}"),
                        }
                    }
                }
            });
        }
    });
    let (_, body) = s.get(&d).unwrap().unwrap();
    assert_eq!(body["n"], json!(threads * bumps));
}

// --------------------------------------------------------------------------
// persistence
// --------------------------------------------------------------------------

#[test]
fn persist_restore_round_trips_exactly() {
    let s = MemDocStore::new();
    for i in 0..300 {
        let d = id(&format!("doc-{i}"));
        s.put(
            &d,
            json!({
                "i": i,
                "f": i as f64 * 0.5,
                "s": format!("text {i}"),
                "nested": {"z": [1, 2, 3], "a": null, "b": true},
                "unicode": "ಕನ್ನಡ नमस्ते",
            }),
            None,
        )
        .unwrap();
        // Bump some of them so versions vary.
        if i % 3 == 0 {
            s.put(&d, json!({ "i": i, "bumped": true }), Some(1))
                .unwrap();
        }
    }
    s.put(&id("scalar"), json!(42), None).unwrap();
    s.put(&id("array"), json!([1, "two", null]), None).unwrap();
    s.put(&id("null-doc"), serde_json::Value::Null, None)
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    s.persist(dir.path()).unwrap();
    let back = MemDocStore::restore(dir.path()).unwrap();

    assert_eq!(back.count(), s.count());
    for i in 0..300 {
        let d = id(&format!("doc-{i}"));
        assert_eq!(back.get(&d).unwrap(), s.get(&d).unwrap(), "{d}");
    }
    for d in ["scalar", "array", "null-doc"] {
        assert_eq!(back.get(&id(d)).unwrap(), s.get(&id(d)).unwrap(), "{d}");
    }
    assert_eq!(back.get(&id("absent")).unwrap(), None);

    // Versions survive, so a CAS against the restored store behaves identically.
    assert_eq!(back.version(&id("doc-0")), 2);
    assert!(back.put(&id("doc-0"), json!({}), Some(1)).is_err());
    assert_eq!(back.put(&id("doc-0"), json!({}), Some(2)).unwrap(), 3);

    // The same logical state persists to the same bytes.
    let dir2 = tempfile::tempdir().unwrap();
    s.persist(dir2.path()).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join(DOCS_FILE)).unwrap(),
        std::fs::read(dir2.path().join(DOCS_FILE)).unwrap()
    );
}

#[test]
fn persist_of_an_empty_store_restores_empty() {
    let dir = tempfile::tempdir().unwrap();
    let s = MemDocStore::new();
    s.persist(dir.path()).unwrap();
    let back = MemDocStore::restore(dir.path()).unwrap();
    assert_eq!(back.count(), 0);
}

#[test]
fn persist_creates_the_directory_and_restore_reports_a_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("x/y/z");
    MemDocStore::new().persist(&nested).unwrap();
    assert!(nested.join(DOCS_FILE).exists());
    let err = MemDocStore::restore(dir.path()).unwrap_err();
    assert_eq!(err.status_code(), 500);
}

/// A snapshot taken before the store was compressed must still restore.
///
/// The frame magic is what decides, so this writes the old format by hand -- plain
/// bincode, no zstd frame -- and asserts the current code reads it.
#[test]
fn restores_a_store_written_before_compression() {
    use wagon_core::store::DocStore;
    let dir = tempfile::tempdir().unwrap();

    let (a, b) = ("a".to_string(), "b".to_string());
    let live = MemDocStore::new();
    live.put(&a, serde_json::json!({"n": 1}), None).unwrap();
    live.put(&b, serde_json::json!({"n": 2}), None).unwrap();
    live.persist(dir.path()).unwrap();

    // What the compressed file decodes to, re-encoded the old way.
    let compressed = std::fs::File::open(dir.path().join(DOCS_FILE)).unwrap();
    let payload: Persisted =
        bincode::deserialize_from(zstd::Decoder::new(compressed).unwrap()).unwrap();
    let plain = std::fs::File::create(dir.path().join(DOCS_FILE)).unwrap();
    bincode::serialize_into(std::io::BufWriter::new(plain), &payload).unwrap();

    let restored = MemDocStore::restore(dir.path()).unwrap();
    assert_eq!(restored.count(), 2);
    assert_eq!(
        restored.get(&a).unwrap().unwrap().1,
        serde_json::json!({"n": 1})
    );
    assert_eq!(
        restored.get(&b).unwrap().unwrap().1,
        serde_json::json!({"n": 2})
    );
}

/// A body written before the dictionary existed must still read back after
/// training recompresses it, and one written after must read back too. This is
/// the boundary the two `Body` forms exist to make safe.
#[test]
fn documents_round_trip_across_the_training_boundary() {
    let store = MemDocStore::new();
    let doc = |i: usize| serde_json::json!({"id": i, "name": format!("name {i}"), "tag": "x"});

    // Well under the sample size, so these are stored plain.
    for i in 0..10 {
        store
            .put(&DocId::from(i.to_string()), doc(i), None)
            .unwrap();
    }
    assert!(matches!(&*store.dict.read(), Dict::Training(_)));

    // Cross the threshold, which trains and repacks.
    for i in 10..(DICT_SAMPLES + 10) {
        store
            .put(&DocId::from(i.to_string()), doc(i), None)
            .unwrap();
    }
    assert!(matches!(&*store.dict.read(), Dict::Ready(_)));

    // Everything written before training repacked, and still reads.
    for i in 0..10 {
        let (version, value) = store.get(&DocId::from(i.to_string())).unwrap().unwrap();
        assert_eq!(version, 1);
        assert_eq!(value, doc(i), "document {i} written before training");
    }
    // And a write after training.
    store
        .put(&DocId::from("later".to_string()), doc(99_999), None)
        .unwrap();
    assert_eq!(
        store
            .get(&DocId::from("later".to_string()))
            .unwrap()
            .unwrap()
            .1,
        doc(99_999)
    );
}

/// Training must leave nothing plain, or the saving is not real.
#[test]
fn training_repacks_every_body() {
    let store = MemDocStore::new();
    for i in 0..(DICT_SAMPLES + 50) {
        let v = serde_json::json!({"id": i, "field_one": "aaaa", "field_two": "bbbb"});
        store.put(&DocId::from(i.to_string()), v, None).unwrap();
    }
    let plain: usize = store
        .shards
        .iter()
        .map(|s| {
            s.read()
                .values()
                .filter(|r| matches!(r.body, Body::Plain(_)))
                .count()
        })
        .sum();
    assert_eq!(plain, 0, "every body should be packed after training");
}

/// A snapshot taken after training restores to the same documents. The file
/// holds JSON text either way, so a store that trained and one that did not
/// are interchangeable on disk.
#[test]
fn persist_and_restore_survive_compression() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemDocStore::new();
    let doc = |i: usize| serde_json::json!({"id": i, "body": format!("text {i}"), "ok": true});
    for i in 0..(DICT_SAMPLES + 25) {
        store
            .put(&DocId::from(i.to_string()), doc(i), None)
            .unwrap();
    }
    store.persist(dir.path()).unwrap();

    let back = MemDocStore::restore(dir.path()).unwrap();
    assert_eq!(back.count(), DICT_SAMPLES + 25);
    for i in [0, 1, DICT_SAMPLES - 1, DICT_SAMPLES + 24] {
        assert_eq!(
            back.get(&DocId::from(i.to_string())).unwrap().unwrap().1,
            doc(i),
            "document {i} after restore"
        );
    }
}

// --------------------------------------------------------------------------
// bodies in a file rather than the heap
// --------------------------------------------------------------------------

/// A store whose bodies live in a file, plus the directory holding it.
fn spilled() -> (MemDocStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = MemDocStore::with_spill(dir.path().join("bodies.dat")).unwrap();
    (store, dir)
}

#[test]
fn a_spilled_store_behaves_exactly_like_a_heap_one() {
    let (s, _dir) = spilled();
    let d = id("doc1");

    // Versions.
    assert_eq!(s.put(&d, json!({"n": 1}), None).unwrap(), 1);
    assert_eq!(s.put(&d, json!({"n": 2}), None).unwrap(), 2);
    assert_eq!(s.get(&d).unwrap(), Some((2, json!({"n": 2}))));
    assert_eq!(s.version(&d), 2);

    // Create-if-absent conflicts on an existing document.
    assert!(matches!(
        s.put(&d, json!({"n": 9}), Some(0)),
        Err(WagonError::AlreadyExists(_))
    ));

    // Compare-and-set, stale then current.
    assert!(matches!(
        s.put(&d, json!({"n": 9}), Some(1)),
        Err(WagonError::VersionConflict {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    assert_eq!(s.put(&d, json!({"n": 3}), Some(2)).unwrap(), 3);

    // mget keeps input order and holds misses in place.
    let other = id("doc2");
    s.put(&other, json!({"k": "v"}), None).unwrap();
    let got = s.mget(&[other.clone(), id("absent"), d.clone()]).unwrap();
    assert_eq!(got[0], Some((1, json!({"k": "v"}))));
    assert_eq!(got[1], None);
    assert_eq!(got[2], Some((3, json!({"n": 3}))));

    // Delete, and count.
    assert_eq!(s.count(), 2);
    assert!(s.delete(&d).unwrap());
    assert!(!s.delete(&d).unwrap());
    assert_eq!(s.get(&d).unwrap(), None);
    assert_eq!(s.count(), 1);
}

#[test]
fn a_spilled_store_keeps_no_body_in_the_heap() {
    let (s, _dir) = spilled();
    for i in 0..64 {
        s.put(&id(&format!("d{i}")), json!({"i": i, "s": "text"}), None)
            .unwrap();
    }
    let heap: usize = s
        .shards
        .iter()
        .map(|sh| {
            sh.read()
                .values()
                .filter(|r| !matches!(r.body, Body::Spilled { .. }))
                .count()
        })
        .sum();
    assert_eq!(heap, 0, "every body should be in the file");
    assert!(s.spill_bytes().unwrap() > 0);
}

#[test]
fn spilled_bodies_round_trip_across_the_training_boundary() {
    let (s, _dir) = spilled();
    let doc = |i: usize| json!({"i": i, "name": format!("name-{i}"), "tag": "x"});

    for i in 0..10 {
        s.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }
    assert!(matches!(&*s.dict.read(), Dict::Training(_)));

    for i in 10..DICT_SAMPLES + 25 {
        s.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }
    assert!(matches!(&*s.dict.read(), Dict::Ready(_)));

    // Written before the dictionary existed, read after: these were repacked
    // in place, which means read from the file, compressed, appended again.
    for i in 0..10 {
        assert_eq!(
            s.get(&id(&format!("d{i}"))).unwrap(),
            Some((1, doc(i))),
            "document {i} written before training"
        );
    }
    // And one written after.
    let later = DICT_SAMPLES + 100;
    s.put(&id(&format!("d{later}")), doc(later), None).unwrap();
    assert_eq!(
        s.get(&id(&format!("d{later}"))).unwrap(),
        Some((1, doc(later)))
    );

    // Every body is packed now, and still in the file.
    let unpacked: usize = s
        .shards
        .iter()
        .map(|sh| {
            sh.read()
                .values()
                .filter(|r| !matches!(r.body, Body::Spilled { packed: true, .. }))
                .count()
        })
        .sum();
    assert_eq!(unpacked, 0);
}

#[test]
fn overwrites_and_deletes_leave_accounted_garbage() {
    let (s, _dir) = spilled();
    for i in 0..50 {
        s.put(&id(&format!("d{i}")), json!({"i": i}), None).unwrap();
    }
    assert_eq!(s.spill_live_ratio(), Some(1.0));

    // Overwriting appends a new body and strands the old one.
    for i in 0..50 {
        s.put(&id(&format!("d{i}")), json!({"i": i, "more": "x"}), None)
            .unwrap();
    }
    let after_overwrite = s.spill_live_ratio().unwrap();
    assert!(
        after_overwrite < 1.0,
        "overwritten bodies should count as garbage, ratio was {after_overwrite}"
    );

    // So does deleting.
    for i in 0..50 {
        s.delete(&id(&format!("d{i}"))).unwrap();
    }
    let after_delete = s.spill_live_ratio().unwrap();
    assert!(
        after_delete < after_overwrite,
        "deletes should strand more, {after_delete} vs {after_overwrite}"
    );
    assert_eq!(s.count(), 0);
}

#[test]
fn clearing_gives_the_body_file_space_back() {
    let (s, _dir) = spilled();
    for i in 0..50 {
        s.put(&id(&format!("d{i}")), json!({"i": i}), None).unwrap();
    }
    assert!(s.spill_bytes().unwrap() > 0);
    s.clear();
    assert_eq!(s.spill_bytes(), Some(0));
    assert_eq!(s.count(), 0);
}

#[test]
fn a_spilled_store_persists_and_restores_into_a_fresh_body_file() {
    let (s, _dir) = spilled();
    let doc = |i: usize| json!({"i": i, "name": format!("name-{i}"), "tag": "y"});
    // Past the training boundary, so the snapshot is written from packed
    // bodies that live in the file.
    for i in 0..DICT_SAMPLES + 25 {
        s.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }

    let snap = tempfile::tempdir().unwrap();
    s.persist(snap.path()).unwrap();

    let other = tempfile::tempdir().unwrap();
    let back =
        MemDocStore::restore_with_spill(snap.path(), other.path().join("bodies.dat")).unwrap();

    assert_eq!(back.count(), s.count());
    for i in [0usize, 1, DICT_SAMPLES - 1, DICT_SAMPLES + 24] {
        assert_eq!(
            back.get(&id(&format!("d{i}"))).unwrap(),
            Some((1, doc(i))),
            "document {i} after restore"
        );
    }
    // The restored store spills too, rather than quietly holding bodies in
    // the heap after a restart.
    assert!(back.spill_bytes().unwrap() > 0);
}

#[test]
fn a_snapshot_is_the_same_whether_bodies_were_spilled_or_not() {
    let doc = |i: usize| json!({"i": i, "name": format!("name-{i}")});
    let heap = MemDocStore::new();
    let (file, _dir) = spilled();
    for i in 0..200 {
        heap.put(&id(&format!("d{i}")), doc(i), None).unwrap();
        file.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    heap.persist(a.path()).unwrap();
    file.persist(b.path()).unwrap();
    assert_eq!(
        std::fs::read(a.path().join(DOCS_FILE)).unwrap(),
        std::fs::read(b.path().join(DOCS_FILE)).unwrap(),
        "where a body was held must not change the snapshot"
    );
}

#[test]
fn a_body_is_readable_before_it_reaches_the_disk() {
    let (s, dir) = spilled();
    let d = id("fresh");
    s.put(&d, json!({"written": "just now"}), None).unwrap();
    // Far below the buffer threshold, so nothing has been written yet.
    let on_disk = std::fs::metadata(dir.path().join("bodies.dat"))
        .unwrap()
        .len();
    assert_eq!(on_disk, 0, "the body should still be buffered");
    assert_eq!(
        s.get(&d).unwrap(),
        Some((1, json!({"written": "just now"}))),
        "a buffered body must read back like any other"
    );
}

#[test]
fn compacting_reclaims_what_overwrites_left_behind() {
    let (s, _dir) = spilled();
    let doc = |i: usize, n: usize| json!({"i": i, "gen": n, "pad": "x".repeat(64)});
    for i in 0..200 {
        s.put(&id(&format!("d{i}")), doc(i, 0), None).unwrap();
    }
    // Ten more generations: every earlier body becomes garbage.
    for gen in 1..=10 {
        for i in 0..200 {
            s.put(&id(&format!("d{i}")), doc(i, gen), None).unwrap();
        }
    }
    let before = s.spill_bytes().unwrap();
    assert!(s.spill_live_ratio().unwrap() < 0.2);

    let reclaimed = s.compact_bodies().unwrap();
    let after = s.spill_bytes().unwrap();
    assert!(reclaimed > 0, "compaction should have reclaimed something");
    assert!(after < before, "{after} should be below {before}");
    assert_eq!(reclaimed, before - after);
    assert!(
        s.spill_live_ratio().unwrap() > 0.99,
        "a freshly rewritten file is all live"
    );

    // And every document survived, at its latest generation.
    assert_eq!(s.count(), 200);
    for i in 0..200 {
        assert_eq!(
            s.get(&id(&format!("d{i}"))).unwrap(),
            Some((11, doc(i, 10))),
            "document {i} after compaction"
        );
    }
}

#[test]
fn compacting_survives_a_mix_of_packed_and_plain_bodies() {
    let (s, _dir) = spilled();
    let doc = |i: usize| json!({"i": i, "name": format!("name-{i}")});
    // Across the training boundary, so the file holds both forms, then churn
    // so there is something to reclaim.
    for i in 0..DICT_SAMPLES + 50 {
        s.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }
    for i in 0..500 {
        s.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }
    for i in 500..700 {
        s.delete(&id(&format!("d{i}"))).unwrap();
    }
    let n = s.count();

    s.compact_bodies().unwrap();

    assert_eq!(s.count(), n);
    for i in [0usize, 499, 700, DICT_SAMPLES + 49] {
        let want = s.version(&id(&format!("d{i}")));
        assert_eq!(
            s.get(&id(&format!("d{i}"))).unwrap(),
            Some((want, doc(i))),
            "document {i} after compaction"
        );
    }
    for i in 500..700 {
        assert_eq!(s.get(&id(&format!("d{i}"))).unwrap(), None);
    }
}

#[test]
fn compacting_an_emptied_store_empties_the_file() {
    let (s, _dir) = spilled();
    for i in 0..100 {
        s.put(&id(&format!("d{i}")), json!({"i": i}), None).unwrap();
    }
    for i in 0..100 {
        s.delete(&id(&format!("d{i}"))).unwrap();
    }
    assert!(s.spill_bytes().unwrap() > 0);
    s.compact_bodies().unwrap();
    assert_eq!(s.spill_bytes(), Some(0));
    assert_eq!(s.count(), 0);
}

#[test]
fn compacting_a_store_with_no_body_file_does_nothing() {
    let s = MemDocStore::new();
    s.put(&id("d"), json!({"a": 1}), None).unwrap();
    assert_eq!(s.compact_bodies().unwrap(), 0);
    assert_eq!(s.get(&id("d")).unwrap(), Some((1, json!({"a": 1}))));
}

#[test]
fn a_compacted_store_still_persists_and_restores() {
    let (s, _dir) = spilled();
    let doc = |i: usize| json!({"i": i, "pad": "y".repeat(32)});
    for i in 0..300 {
        s.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }
    for i in 0..300 {
        s.put(&id(&format!("d{i}")), doc(i), None).unwrap();
    }
    s.compact_bodies().unwrap();

    let snap = tempfile::tempdir().unwrap();
    s.persist(snap.path()).unwrap();
    let other = tempfile::tempdir().unwrap();
    let back =
        MemDocStore::restore_with_spill(snap.path(), other.path().join("bodies.dat")).unwrap();
    assert_eq!(back.count(), 300);
    for i in [0usize, 150, 299] {
        assert_eq!(back.get(&id(&format!("d{i}"))).unwrap(), Some((2, doc(i))));
    }
}

// --------------------------------------------------------------------------
// a byte budget, not a record count (#45)
// --------------------------------------------------------------------------

/// The same number of writes, with bodies two orders of magnitude apart,
/// must settle at roughly the same *bytes* and very different counts.
///
/// That is the whole of #45 item 1: `--doc-cache-entries` bounds records, so
/// the memory it implies depends on how big they are, which is a property of
/// the data rather than of the machine being sized.
#[test]
fn a_byte_budget_bounds_memory_whatever_the_records_weigh() {
    fn settle(body_len: usize, budget: u64) -> (usize, u64) {
        let mut store = MemDocStore::new();
        store.set_capacity_bytes(Some(budget));
        let filler = "x".repeat(body_len);
        for i in 0..3000u64 {
            store
                .put(&id(&format!("d{i}")), json!({"t": filler}), None)
                .unwrap();
            // Records newer than the last commit are pinned, so without a
            // commit nothing is evictable and the budget cannot bind.
            // `committed_through` also advances the store's own generation,
            // so this must be the generation the store is actually at: a
            // large constant would pin every record written afterwards.
            store.committed_through(store.generation.load(Ordering::Acquire));
        }
        (store.count(), store.resident_bytes())
    }

    const BUDGET: u64 = 1024 * 1024;
    let (small_n, small_b) = settle(16, BUDGET);
    let (large_n, large_b) = settle(4096, BUDGET);

    // Eviction is batched and the per-record overhead is an estimate, so
    // this is an order-of-magnitude check rather than an exact one.
    for (what, bytes) in [("16-byte", small_b), ("4096-byte", large_b)] {
        assert!(
            bytes <= BUDGET * 3,
            "{what} bodies settled at {bytes} against a {BUDGET} budget"
        );
    }
    // And the count is what moves. Were this a record cap in disguise, the
    // two would settle at the same number of documents.
    assert!(
        small_n > large_n * 2,
        "16-byte and 4096-byte bodies settled at {small_n} and {large_n} \
         records, which is a record count rather than a byte budget"
    );
}

/// A byte-capped store is a cache for the same reason a record-capped one
/// is, so it must refuse to snapshot. The refusal checked only `capacity`
/// until the byte budget was added, which would have written a file that
/// looks complete and is not.
#[test]
fn a_byte_capped_store_refuses_to_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = MemDocStore::new();
    store.set_capacity_bytes(Some(4096));
    store.put(&id("a"), json!({"t": "x"}), None).unwrap();
    let err = store
        .persist(&dir.path().join("snap"))
        .expect_err("a byte-capped store wrote a snapshot");
    assert!(format!("{err}").contains("cache"), "{err}");
}

/// Replacing a document must not leak its old body's bytes into the total,
/// and deleting must give them back. A mismatched add and subtract here is
/// a store that slowly believes it is full and evicts everything.
#[test]
fn the_byte_total_follows_replacements_and_deletes() {
    let mut store = MemDocStore::new();
    store.set_capacity_bytes(Some(u64::MAX));
    let big = json!({"t": "x".repeat(4096)});
    let small = json!({"t": "y"});

    store.put(&id("a"), big, None).unwrap();
    let after_big = store.resident_bytes();
    store.put(&id("a"), small, None).unwrap();
    let after_small = store.resident_bytes();
    assert!(
        after_small < after_big,
        "replacing a 4 KiB body with a 1-byte one did not shrink the total: \
         {after_big} then {after_small}"
    );

    store.delete(&id("a")).unwrap();
    assert_eq!(
        store.resident_bytes(),
        0,
        "deleting the only document left bytes behind"
    );
}

/// The hit and miss counters are what someone sizing a cap watches, so they
/// have to count the thing the name says (#45 item 5).
#[test]
fn reads_are_counted_as_hits_and_misses() {
    let store = MemDocStore::new();
    store.put(&id("a"), json!({"t": 1}), None).unwrap();

    assert_eq!(store.hit_miss(), (0, 0), "a write is not a read");

    store.get(&id("a")).unwrap();
    assert_eq!(store.hit_miss(), (1, 0));

    store.get(&id("absent")).unwrap();
    assert_eq!(store.hit_miss(), (1, 1));

    // mget counts per document, not per call: three ids, two of them
    // absent, is one hit and two misses.
    store.mget(&[id("a"), id("x"), id("y")]).unwrap();
    assert_eq!(store.hit_miss(), (2, 3));
}

/// With a cap set, a miss means evicted rather than absent -- which is the
/// reading that makes the counter worth having. This pins that an eviction
/// actually produces one.
#[test]
fn an_evicted_record_reads_as_a_miss() {
    let mut store = MemDocStore::new();
    store.set_capacity(Some(64));
    for i in 0..4000u64 {
        store
            .put(&id(&format!("d{i}")), json!({"t": i}), None)
            .unwrap();
        store.committed_through(store.generation.load(Ordering::Acquire));
    }
    assert!(
        store.count() < 4000,
        "nothing was evicted, so this proves nothing: {} records",
        store.count()
    );

    let (h0, m0) = store.hit_miss();
    let mut misses = 0;
    for i in 0..4000u64 {
        if store.get(&id(&format!("d{i}"))).unwrap().is_none() {
            misses += 1;
        }
    }
    let (h1, m1) = store.hit_miss();
    assert_eq!(m1 - m0, misses, "misses counted do not match misses seen");
    assert_eq!(h1 - h0, 4000 - misses);
    assert!(misses > 0, "a capped store at 64 held all 4000 documents");
}
