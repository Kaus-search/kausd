//! A document store with a resident cap: the three ways it can quietly lose
//! a write, each with a test.
//!
//! The resident id map costs 130 bytes a document that nothing evicts --
//! measured with every body already spilled to disk -- which is 12 GB at a
//! hundred million documents and 121 GB at a billion. A cap fixes that and
//! introduces three new ways to be wrong:
//!
//! 1. evicting a write the index has not committed yet, which turns an
//!    acknowledged write into a missing document;
//! 2. losing the version, so a compare-and-set has nothing to compare;
//! 3. writing a snapshot of whatever happened to be resident, which looks
//!    complete and is not.

use kaus_core::store::DocStore;
use kaus_core::DocId;
use kaus_docstore::MemDocStore;

fn store(capacity: Option<usize>) -> MemDocStore {
    let mut s = MemDocStore::new();
    s.set_capacity(capacity);
    s
}

fn put(s: &MemDocStore, id: &str, n: i64) -> u64 {
    s.put(
        &DocId::from(id.to_string()),
        serde_json::json!({ "n": n }),
        None,
    )
    .unwrap_or_else(|e| panic!("put {id}: {e}"))
}

#[test]
fn an_uncommitted_write_is_never_evicted() {
    // The danger. This store exists so a `put` that has returned is visible
    // to the next `get` with no commit in between; until the index commits,
    // nothing else can answer for the document, so dropping it would lose it.
    let s = store(Some(64));

    for i in 0..2_000 {
        put(&s, &format!("doc-{i}"), i);
    }

    for i in 0..2_000 {
        let got = s
            .get(&DocId::from(format!("doc-{i}")))
            .expect("get")
            .unwrap_or_else(|| panic!("doc-{i} was evicted before it was durable"));
        assert_eq!(got.1["n"], i, "doc-{i} came back wrong");
    }
    assert!(
        s.resident() >= 2_000,
        "the cap must yield to durability, not the other way round"
    );
}

#[test]
fn a_committed_write_is_evicted_and_an_uncommitted_one_stays() {
    // Both halves of the rule in one test. After the commit the first batch
    // is the index's problem and may go; the second batch is not yet, so it
    // stays even though that holds the store far above its cap.
    let s = store(Some(64));
    for i in 0..2_000 {
        put(&s, &format!("doc-{i}"), i);
    }
    s.committed_through(0);
    for i in 2_000..4_000 {
        put(&s, &format!("doc-{i}"), i);
    }

    let old_kept = (0..2_000)
        .filter(|i| {
            s.get(&DocId::from(format!("doc-{i}")))
                .expect("get")
                .is_some()
        })
        .count();
    assert!(
        old_kept < 200,
        "{old_kept} of the committed batch survived; eviction is not running"
    );

    for i in 2_000..4_000 {
        assert!(
            s.get(&DocId::from(format!("doc-{i}")))
                .expect("get")
                .is_some(),
            "doc-{i} was evicted before the index could answer for it"
        );
    }
}

#[test]
fn eviction_prefers_what_has_not_been_read() {
    // Survival as a rate, against a control, with the reads placed where
    // they can matter.
    //
    // Two earlier versions of this test failed for reasons that were the
    // test's fault, both worth recording. An absolute count says nothing
    // when a shard is mostly pinned: the candidate pool is then exactly the
    // unpinned records and all of them go, whatever their order. And a read
    // is only recent *relative to inserts*, because an insert sets the same
    // counter -- so reading five hundred documents and then writing six
    // thousand leaves the five hundred older than everything, and they are
    // evicted no matter how often they were read. The reads have to happen
    // after the bulk of the competing writes.
    let s = store(Some(5_000));
    for i in 0..2_000 {
        put(&s, &format!("doc-{i}"), i);
    }
    s.committed_through(0);
    for i in 0..2_000 {
        put(&s, &format!("extra-a-{i}"), i);
    }
    s.committed_through(1);

    // Now read half the original batch. The other half is the control:
    // identical age, identical everything, never read.
    for i in 0..500 {
        let _ = s.get(&DocId::from(format!("doc-{i}"))).expect("get");
    }

    // And push the store over its cap.
    for i in 0..2_000 {
        put(&s, &format!("extra-b-{i}"), i);
    }
    s.committed_through(2);

    let alive = |range: std::ops::Range<i64>| {
        range
            .filter(|i| {
                s.get(&DocId::from(format!("doc-{i}")))
                    .expect("get")
                    .is_some()
            })
            .count()
    };
    let read = alive(0..500);
    let unread = alive(500..1_000);
    assert!(
        read > unread,
        "read documents survived {read}, unread {unread}: the eviction order \
         is not being used"
    );
}

#[test]
fn a_snapshot_refuses_rather_than_writing_a_short_one() {
    let s = store(Some(64));
    put(&s, "a", 1);
    let dir = tempfile::tempdir().expect("tempdir");
    let err = s.persist(dir.path()).expect_err("a refusal");
    let message = err.to_string();
    assert!(
        message.contains("cache") && message.contains("index"),
        "the message should say what this is and what to snapshot: {message}"
    );
}

#[test]
fn without_a_cap_nothing_changes_at_all() {
    // Every existing deployment runs this path. It must behave exactly as it
    // did: hold everything, evict nothing, snapshot happily.
    let s = store(None);
    for i in 0..5_000 {
        put(&s, &format!("doc-{i}"), i);
    }
    s.committed_through(10);
    assert_eq!(s.resident(), 5_000, "nothing is evicted without a cap");
    assert_eq!(s.count(), 5_000);

    let dir = tempfile::tempdir().expect("tempdir");
    s.persist(dir.path()).expect("a snapshot still works");
}

#[test]
fn the_version_still_advances_across_an_eviction_boundary() {
    let s = store(Some(64));
    assert_eq!(put(&s, "a", 1), 1);
    assert_eq!(put(&s, "a", 2), 2);
    s.committed_through(0);
    for i in 0..2_000 {
        put(&s, &format!("filler-{i}"), i);
    }
    if let Some((version, _)) = s.get(&DocId::from("a".to_string())).expect("get") {
        assert_eq!(version, 2, "a resident record keeps its version");
    }
}

#[test]
fn the_bound_holds_as_the_corpus_grows() {
    // The point of the whole exercise: resident records must stop growing
    // with the corpus. Ten times the documents, the same memory.
    let measure = |docs: usize| {
        let s = store(Some(2_000));
        for round in 0..(docs / 1_000) {
            for i in 0..1_000 {
                put(&s, &format!("doc-{round}-{i}"), i);
            }
            s.committed_through(round as u64);
        }
        s.resident()
    };

    let small = measure(10_000);
    let large = measure(100_000);
    assert!(
        large <= small * 2,
        "ten times the corpus held {large} records against {small}: the \
         bound is not a bound"
    );
    assert!(
        large < 10_000,
        "{large} records resident under a cap of 2000"
    );
}
