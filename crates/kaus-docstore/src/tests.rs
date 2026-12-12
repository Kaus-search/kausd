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
        KausError::AlreadyExists(got) => assert_eq!(got, "doc1"),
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
        KausError::VersionConflict {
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
        KausError::VersionConflict {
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
                Err(KausError::VersionConflict {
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
                Err(KausError::AlreadyExists(_)) => {}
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
                            Err(KausError::VersionConflict { .. }) => continue,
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
    use kaus_core::store::DocStore;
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
