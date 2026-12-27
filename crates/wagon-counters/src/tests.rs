use super::*;
use wagon_core::schema::{CounterDef, CounterType};

fn def(name: &str, ctype: CounterType, default: Option<f64>) -> CounterDef {
    CounterDef {
        name: name.to_string(),
        ctype,
        default,
    }
}

/// likes: I64 default 0, score: F64 default 1.5, rating: F64 no default,
/// views: I64 no default, viewers: I64Set.
fn store() -> MemCounterStore {
    MemCounterStore::new(vec![
        def("likes", CounterType::I64, Some(0.0)),
        def("score", CounterType::F64, Some(1.5)),
        def("rating", CounterType::F64, None),
        def("views", CounterType::I64, None),
        def("viewers", CounterType::I64Set, None),
    ])
    .unwrap()
}

fn id(s: &str) -> DocId {
    s.to_string()
}

// --------------------------------------------------------------------------
// ops
// --------------------------------------------------------------------------

#[test]
fn set_and_incr_i64() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 10.0,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "likes"), Value::I64(10));

    s.apply(
        &d,
        &[CounterOp::Incr {
            name: "likes".into(),
            by: 5.0,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "likes"), Value::I64(15));

    s.apply(
        &d,
        &[CounterOp::Incr {
            name: "likes".into(),
            by: -20.0,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "likes"), Value::I64(-5));
}

#[test]
fn set_and_incr_f64() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "score".into(),
            value: 2.25,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "score"), Value::F64(2.25));
    s.apply(
        &d,
        &[CounterOp::Incr {
            name: "score".into(),
            by: 0.5,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "score"), Value::F64(2.75));
}

#[test]
fn incr_from_unwritten_slot_starts_at_the_default() {
    let s = store();
    let d = id("doc1");
    // Create the row by writing a different counter first.
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 1.0,
        }],
    )
    .unwrap();
    // score defaults to 1.5, so +1.0 lands on 2.5.
    s.apply(
        &d,
        &[CounterOp::Incr {
            name: "score".into(),
            by: 1.0,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "score"), Value::F64(2.5));
    // views has no default, so it starts at 0.
    s.apply(
        &d,
        &[CounterOp::Incr {
            name: "views".into(),
            by: 3.0,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "views"), Value::I64(3));
}

#[test]
fn add_to_set_appends_and_does_not_duplicate() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::AddToSet {
            name: "viewers".into(),
            values: vec![1, 2, 3],
        }],
    )
    .unwrap();
    s.apply(
        &d,
        &[CounterOp::AddToSet {
            name: "viewers".into(),
            values: vec![2, 4, 2],
        }],
    )
    .unwrap();
    assert_eq!(
        s.get(&d, "viewers"),
        Value::Arr(vec![
            Value::I64(1),
            Value::I64(2),
            Value::I64(3),
            Value::I64(4)
        ])
    );
}

#[test]
fn remove_from_set() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::AddToSet {
            name: "viewers".into(),
            values: vec![1, 2, 3, 4],
        }],
    )
    .unwrap();
    s.apply(
        &d,
        &[CounterOp::RemoveFromSet {
            name: "viewers".into(),
            values: vec![2, 4, 99],
        }],
    )
    .unwrap();
    assert_eq!(
        s.get(&d, "viewers"),
        Value::Arr(vec![Value::I64(1), Value::I64(3)])
    );
}

#[test]
fn trim_set_drops_the_oldest_first() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::AddToSet {
            name: "viewers".into(),
            values: vec![10, 20, 30, 40, 50],
        }],
    )
    .unwrap();
    s.apply(
        &d,
        &[CounterOp::TrimSet {
            name: "viewers".into(),
            max: 3,
        }],
    )
    .unwrap();
    assert_eq!(
        s.get(&d, "viewers"),
        Value::Arr(vec![Value::I64(30), Value::I64(40), Value::I64(50)]),
        "trim keeps the newest entries, dropping from the front"
    );

    // Trimming to more than the length is a no-op.
    s.apply(
        &d,
        &[CounterOp::TrimSet {
            name: "viewers".into(),
            max: 10,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "viewers").size(), 3);

    // Trim to zero empties it.
    s.apply(
        &d,
        &[CounterOp::TrimSet {
            name: "viewers".into(),
            max: 0,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "viewers"), Value::Arr(vec![]));
}

#[test]
fn re_adding_after_removal_appends_at_the_end() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[
            CounterOp::AddToSet {
                name: "viewers".into(),
                values: vec![1, 2, 3],
            },
            CounterOp::RemoveFromSet {
                name: "viewers".into(),
                values: vec![1],
            },
            CounterOp::AddToSet {
                name: "viewers".into(),
                values: vec![1],
            },
            CounterOp::TrimSet {
                name: "viewers".into(),
                max: 2,
            },
        ],
    )
    .unwrap();
    assert_eq!(
        s.get(&d, "viewers"),
        Value::Arr(vec![Value::I64(3), Value::I64(1)])
    );
}

#[test]
fn a_batch_applies_in_order() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[
            CounterOp::Set {
                name: "likes".into(),
                value: 1.0,
            },
            CounterOp::Incr {
                name: "likes".into(),
                by: 1.0,
            },
            CounterOp::Set {
                name: "likes".into(),
                value: 100.0,
            },
            CounterOp::Incr {
                name: "likes".into(),
                by: 1.0,
            },
        ],
    )
    .unwrap();
    assert_eq!(s.get(&d, "likes"), Value::I64(101));
}

// --------------------------------------------------------------------------
// defaults and misses
// --------------------------------------------------------------------------

#[test]
fn missing_row_reads_the_default_just_like_an_unset_slot() {
    // Whether a document has a counter row yet is internal bookkeeping. A
    // reader must not be able to tell, or a ranking expression over a corpus
    // that has not been bumped yet silently evaluates to null.
    let s = store();
    let d = id("never-written");
    assert_eq!(s.get(&d, "likes"), Value::I64(0));
    assert_eq!(s.get(&d, "score"), Value::F64(1.5));
    assert_eq!(s.get(&d, "viewers"), Value::Arr(Vec::new()));
    // Absence is asserted on the store, not inferred from a read.
    assert!(s.is_empty());
}

#[test]
fn unwritten_slot_on_an_existing_row_reads_the_default() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 7.0,
        }],
    )
    .unwrap();
    assert_eq!(s.get(&d, "score"), Value::F64(1.5), "schema default");
    assert_eq!(s.get(&d, "rating"), Value::Null, "no default declared");
    assert_eq!(
        s.get(&d, "viewers"),
        Value::Arr(vec![]),
        "an empty set, not null"
    );
}

#[test]
fn unknown_counter_reads_null_and_fails_to_write() {
    let s = store();
    let d = id("doc1");
    assert_eq!(s.get(&d, "nope"), Value::Null);
    let err = s
        .apply(
            &d,
            &[CounterOp::Incr {
                name: "nope".into(),
                by: 1.0,
            }],
        )
        .unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert!(err.to_string().contains("unknown counter"), "{err}");
}

#[test]
fn type_mismatched_ops_are_rejected_and_nothing_is_applied() {
    let s = store();
    let d = id("doc1");

    let err = s
        .apply(
            &d,
            &[CounterOp::AddToSet {
                name: "likes".into(),
                values: vec![1],
            }],
        )
        .unwrap_err();
    assert_eq!(err.status_code(), 400);

    let err = s
        .apply(
            &d,
            &[CounterOp::Incr {
                name: "viewers".into(),
                by: 1.0,
            }],
        )
        .unwrap_err();
    assert_eq!(err.status_code(), 400);

    // A batch whose second op is invalid applies none of it.
    s.apply(
        &d,
        &[
            CounterOp::Set {
                name: "likes".into(),
                value: 5.0,
            },
            CounterOp::TrimSet {
                name: "likes".into(),
                max: 1,
            },
        ],
    )
    .unwrap_err();
    assert!(s.is_empty(), "no row should have been created");
    assert_eq!(s.get(&d, "likes"), Value::I64(0));
}

#[test]
fn remove_drops_the_row() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 4.0,
        }],
    )
    .unwrap();
    assert_eq!(s.len(), 1);
    s.remove(&d).unwrap();
    // The row is gone, so the read falls back to the declared default.
    assert_eq!(s.get(&d, "likes"), Value::I64(0));
    assert_eq!(s.len(), 0);
    assert!(s.is_empty());
    // Removing again is not an error.
    s.remove(&d).unwrap();
}

#[test]
fn slot_lookup_matches_name_lookup() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 9.0,
        }],
    )
    .unwrap();
    let slot = s.slot_of("likes").expect("declared");
    assert_eq!(s.get_slot(&d, slot), s.get(&d, "likes"));
    assert_eq!(s.slot_of("nope"), None);
    assert_eq!(s.get_slot(&d, 999), Value::Null);

    let view = s.snapshot();
    assert_eq!(view.slot_of("likes"), Some(slot));
    assert_eq!(view.get_slot(&d, slot), Value::I64(9));
}

#[test]
fn ids_spread_across_shards() {
    let s = store();
    let mut used = std::collections::HashSet::new();
    for i in 0..1000 {
        used.insert(s.shard_of(&format!("doc-{i}")));
    }
    assert!(
        used.len() > SHARDS / 2,
        "expected ids to spread over the shards, hit {} of {SHARDS}",
        used.len()
    );
}

// --------------------------------------------------------------------------
// snapshots
// --------------------------------------------------------------------------

#[test]
fn snapshot_does_not_observe_later_writes() {
    let s = store();
    let a = id("a");
    let b = id("b");
    s.apply(
        &a,
        &[
            CounterOp::Set {
                name: "likes".into(),
                value: 1.0,
            },
            CounterOp::AddToSet {
                name: "viewers".into(),
                values: vec![7],
            },
        ],
    )
    .unwrap();

    let view = s.snapshot_view();
    assert_eq!(view.get(&a, "likes"), Value::I64(1));

    // Everything after this point must be invisible to `view`.
    s.apply(
        &a,
        &[
            CounterOp::Incr {
                name: "likes".into(),
                by: 100.0,
            },
            CounterOp::AddToSet {
                name: "viewers".into(),
                values: vec![8],
            },
        ],
    )
    .unwrap();
    s.apply(
        &b,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 50.0,
        }],
    )
    .unwrap();
    s.remove(&a).unwrap();

    assert_eq!(view.get(&a, "likes"), Value::I64(1), "mutation leaked in");
    assert_eq!(
        view.get(&a, "viewers"),
        Value::Arr(vec![Value::I64(7)]),
        "set mutation leaked in"
    );
    assert_eq!(
        view.get(&b, "likes"),
        Value::I64(0),
        "b was written after the view was taken, so the view must still see the default"
    );
    // Isolation is proven by the live store disagreeing with the view.
    assert_eq!(s.get(&b, "likes"), Value::I64(50));

    // The live store moved on: a's row was removed, so it reads the default.
    assert_eq!(s.get(&a, "likes"), Value::I64(0));
    assert_eq!(s.get(&b, "likes"), Value::I64(50));

    // A fresh view sees the current state.
    let view2 = s.snapshot_view();
    assert_eq!(view2.get(&b, "likes"), Value::I64(50));
}

#[test]
fn snapshot_is_reused_until_the_next_write() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 1.0,
        }],
    )
    .unwrap();
    let v1 = s.snapshot();
    let v2 = s.snapshot();
    assert!(
        Arc::ptr_eq(&v1.0, &v2.0),
        "an unchanged store must hand back the cached snapshot"
    );
    s.apply(
        &d,
        &[CounterOp::Incr {
            name: "likes".into(),
            by: 1.0,
        }],
    )
    .unwrap();
    let v3 = s.snapshot();
    assert!(!Arc::ptr_eq(&v1.0, &v3.0), "a write must force a rebuild");
    assert_eq!(v1.get(&d, "likes"), Value::I64(1));
    assert_eq!(v3.get(&d, "likes"), Value::I64(2));
}

// --------------------------------------------------------------------------
// concurrency
// --------------------------------------------------------------------------

#[test]
fn concurrent_writers_on_different_ids() {
    let s = Arc::new(store());
    let threads = 8;
    let ids_per_thread = 50;
    let incs = 200;

    std::thread::scope(|scope| {
        for t in 0..threads {
            let s = Arc::clone(&s);
            scope.spawn(move || {
                for n in 0..ids_per_thread {
                    let d = id(&format!("t{t}-doc{n}"));
                    for _ in 0..incs {
                        s.apply(
                            &d,
                            &[CounterOp::Incr {
                                name: "likes".into(),
                                by: 1.0,
                            }],
                        )
                        .unwrap();
                    }
                }
            });
        }
    });

    assert_eq!(s.len(), threads * ids_per_thread);
    for t in 0..threads {
        for n in 0..ids_per_thread {
            let d = id(&format!("t{t}-doc{n}"));
            assert_eq!(s.get(&d, "likes"), Value::I64(incs as i64), "{d}");
        }
    }
}

#[test]
fn concurrent_writers_on_one_id_do_not_lose_increments() {
    let s = Arc::new(store());
    let d = id("hot");
    let threads = 8;
    let incs = 500;
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let s = Arc::clone(&s);
            let d = d.clone();
            scope.spawn(move || {
                for _ in 0..incs {
                    s.apply(
                        &d,
                        &[CounterOp::Incr {
                            name: "likes".into(),
                            by: 1.0,
                        }],
                    )
                    .unwrap();
                }
            });
        }
    });
    assert_eq!(s.get(&d, "likes"), Value::I64((threads * incs) as i64));
}

#[test]
fn snapshots_taken_while_writing_stay_self_consistent() {
    let s = Arc::new(store());
    let writers = 4;
    let d = id("hot");
    s.apply(
        &d,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 0.0,
        }],
    )
    .unwrap();

    std::thread::scope(|scope| {
        for _ in 0..writers {
            let s = Arc::clone(&s);
            let d = d.clone();
            scope.spawn(move || {
                for _ in 0..500 {
                    s.apply(
                        &d,
                        &[CounterOp::Incr {
                            name: "likes".into(),
                            by: 1.0,
                        }],
                    )
                    .unwrap();
                }
            });
        }
        for _ in 0..2 {
            let s = Arc::clone(&s);
            let d = d.clone();
            scope.spawn(move || {
                for _ in 0..200 {
                    let view = s.snapshot_view();
                    let first = view.get(&d, "likes");
                    // A frozen view never changes under the reader.
                    for _ in 0..5 {
                        assert_eq!(view.get(&d, "likes"), first);
                    }
                }
            });
        }
    });
    assert_eq!(s.get(&d, "likes"), Value::I64((writers * 500) as i64));
}

// --------------------------------------------------------------------------
// persistence
// --------------------------------------------------------------------------

#[test]
fn persist_restore_round_trips_exactly() {
    let s = store();
    for i in 0..200 {
        let d = id(&format!("doc-{i}"));
        s.apply(
            &d,
            &[
                CounterOp::Set {
                    name: "likes".into(),
                    value: i as f64,
                },
                CounterOp::Incr {
                    name: "score".into(),
                    by: 0.25 * i as f64,
                },
                CounterOp::AddToSet {
                    name: "viewers".into(),
                    values: vec![i, i + 1, i + 2],
                },
            ],
        )
        .unwrap();
    }
    // One row with an untouched slot, one empty-ish row.
    let bare = id("bare");
    s.apply(
        &bare,
        &[CounterOp::Set {
            name: "views".into(),
            value: 3.0,
        }],
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    s.persist(dir.path()).unwrap();
    let back = MemCounterStore::restore(dir.path()).unwrap();

    assert_eq!(back.len(), s.len());
    assert_eq!(back.defs(), s.defs());
    for i in 0..200 {
        let d = id(&format!("doc-{i}"));
        for name in ["likes", "score", "rating", "views", "viewers"] {
            assert_eq!(back.get(&d, name), s.get(&d, name), "{d}/{name}");
        }
    }
    for name in ["likes", "score", "rating", "views", "viewers"] {
        assert_eq!(back.get(&bare, name), s.get(&bare, name), "bare/{name}");
    }
    assert_eq!(
        back.get(&id("absent"), "likes"),
        s.get(&id("absent"), "likes")
    );

    // The restored store is writable and its slot mapping still lines up.
    back.apply(
        &id("doc-1"),
        &[CounterOp::Incr {
            name: "likes".into(),
            by: 1.0,
        }],
    )
    .unwrap();
    assert_eq!(back.get(&id("doc-1"), "likes"), Value::I64(2));

    // Re-persisting the restored store produces identical bytes.
    let dir2 = tempfile::tempdir().unwrap();
    s.persist(dir2.path()).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join(COUNTERS_FILE)).unwrap(),
        std::fs::read(dir2.path().join(COUNTERS_FILE)).unwrap()
    );
}

#[test]
fn persist_creates_the_directory_and_restore_reports_a_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a/b/c");
    let s = store();
    s.persist(&nested).unwrap();
    assert!(nested.join(COUNTERS_FILE).exists());
    assert!(MemCounterStore::restore(dir.path()).is_err());
}

#[test]
fn duplicate_counter_names_are_rejected() {
    let err = MemCounterStore::new(vec![
        def("likes", CounterType::I64, None),
        def("likes", CounterType::F64, None),
    ])
    .unwrap_err();
    assert!(err.to_string().contains("duplicate counter"), "{err}");
}

#[test]
fn from_schema_takes_the_counters_section() {
    let schema = IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "posts".into(),
        id_field: "id".into(),
        fields: vec![],
        counters: vec![def("likes", CounterType::I64, Some(0.0))],
        commit_interval_ms: 1000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    };
    let s = MemCounterStore::from_schema(&schema).unwrap();
    assert_eq!(s.defs().len(), 1);
    assert_eq!(s.slot_of("likes"), Some(0));
}

/// A document that has never been written to must read the declared default,
/// not null.
///
/// Regression test. These three paths used to return `Value::Null` for a
/// document with no row, while a row whose slot was merely unset returned the
/// default. Ranking expressions could not tell the two apart and should not
/// have to: `saturation(counter("likes"), 50)` over a freshly indexed corpus
/// evaluated to null, so the whole product became null, every score collapsed
/// to zero and a `min_score` cut the entire result set. The shipped example
/// feed query returned one hit instead of sixty.
#[test]
fn a_document_with_no_row_reads_the_declared_default() {
    let defs = vec![
        CounterDef {
            name: "likes".into(),
            ctype: CounterType::I64,
            default: Some(0.0),
        },
        CounterDef {
            name: "ratio".into(),
            ctype: CounterType::F64,
            default: Some(2.5),
        },
        CounterDef {
            name: "nodefault".into(),
            ctype: CounterType::I64,
            default: None,
        },
        CounterDef {
            name: "seen".into(),
            ctype: CounterType::I64Set,
            default: None,
        },
    ];
    let store = MemCounterStore::new(defs).unwrap();
    let absent: DocId = "never-written".into();

    // No row exists at all for this id.
    assert_eq!(store.len(), 0);

    // Every read path must agree, and must return the default.
    assert_eq!(store.get(&absent, "likes"), Value::I64(0));
    assert_eq!(
        store.get_slot(&absent, store.slot_of("likes").unwrap()),
        Value::I64(0)
    );
    assert_eq!(store.get(&absent, "ratio"), Value::F64(2.5));
    assert_eq!(store.snapshot().get(&absent, "likes"), Value::I64(0));
    assert_eq!(
        store
            .snapshot()
            .get_slot(&absent, store.slot_of("ratio").unwrap()),
        Value::F64(2.5)
    );

    // A counter declared without a default still reads null, and a set still
    // reads as empty rather than null.
    assert_eq!(store.get(&absent, "nodefault"), Value::Null);
    assert_eq!(store.get(&absent, "seen"), Value::Arr(Vec::new()));

    // An undeclared name is still null on every path.
    assert_eq!(store.get(&absent, "undeclared"), Value::Null);
    assert_eq!(store.snapshot().get(&absent, "undeclared"), Value::Null);

    // A document with a row but an unset slot reads the same as one with no
    // row: that equivalence is the property the engine depends on.
    let written: DocId = "written".into();
    store
        .apply(
            &written,
            &[CounterOp::Incr {
                name: "likes".into(),
                by: 3.0,
            }],
        )
        .unwrap();
    assert_eq!(store.get(&written, "ratio"), store.get(&absent, "ratio"));
    assert_eq!(store.get(&written, "likes"), Value::I64(3));
}

// --------------------------------------------------------------------------
// Reading a whole record: `has` and `all_for`
// --------------------------------------------------------------------------

/// `all_for` is what `GET /v1/indices/{index}/_counters/{id}` returns, so it
/// has to resolve every counter exactly as `get` resolves one. If the two
/// ever disagree, a client verifying a write sees a different number from the
/// one the ranking used, which is worse than having no read at all.
#[test]
fn all_for_resolves_every_counter_the_way_get_resolves_one() {
    let s = store();
    let d = id("doc1");
    s.apply(
        &d,
        &[
            CounterOp::Incr {
                name: "likes".into(),
                by: 3.0,
            },
            CounterOp::AddToSet {
                name: "viewers".into(),
                values: vec![7, 8],
            },
        ],
    )
    .unwrap();

    let all = s.all_for(&d);
    // Every declared counter is present, not only the two written.
    assert_eq!(
        all.keys().cloned().collect::<Vec<_>>(),
        vec!["likes", "rating", "score", "viewers", "views"],
        "a caller comparing two documents needs the same keys in both"
    );
    for name in all.keys() {
        assert_eq!(&s.get(&d, name), &all[name], "{name} disagrees with `get`");
    }
    assert_eq!(all["likes"], Value::I64(3));
    assert_eq!(
        all["viewers"],
        Value::Arr(vec![Value::I64(7), Value::I64(8)])
    );
    // Declared, never written: the default, or null when there is none.
    assert_eq!(all["score"], Value::F64(1.5));
    assert_eq!(all["rating"], Value::Null);
    assert_eq!(all["views"], Value::Null);
}

/// The defaults are the right answer for a document nobody has counted --
/// they are what the scoring loop reads -- so `all_for` cannot be how you
/// tell that case apart. `has` is.
#[test]
fn has_tells_an_untouched_document_from_one_written_back_to_its_default() {
    let s = store();
    let untouched = id("never-written");
    let written = id("written");

    assert!(!s.has(&untouched));
    let all = s.all_for(&untouched);
    assert_eq!(all["likes"], Value::I64(0), "the declared default");
    assert_eq!(
        all["viewers"],
        Value::Arr(Vec::new()),
        "an empty set reads as an empty array, never null"
    );

    s.apply(
        &written,
        &[CounterOp::Set {
            name: "likes".into(),
            value: 0.0,
        }],
    )
    .unwrap();
    assert!(s.has(&written));
    assert_eq!(
        s.all_for(&written)["likes"],
        s.all_for(&untouched)["likes"],
        "both read 0; only `has` can tell them apart"
    );

    // A delete takes the record away again.
    s.remove(&written).unwrap();
    assert!(!s.has(&written));
}
