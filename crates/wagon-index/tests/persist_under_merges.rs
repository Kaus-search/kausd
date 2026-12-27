//! A snapshot is taken while merges run, which nothing stops.
//!
//! Taken by copying the directory, one now and then failed because a merge had
//! deleted a file that was about to be copied, and one now and then named a
//! segment it did not have.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use wagon_core::{Document, IndexSchema};
use wagon_index::WagonIndex;

fn schema() -> IndexSchema {
    serde_json::from_value(serde_json::json!({
        "name": "t", "id_field": "id", "commit_interval_ms": 60_000,
        "fields": [{"name": "id", "type": "keyword", "stored": true, "indexed": true, "fast": true}],
    }))
    .unwrap()
}

/// What a restore does with it: open it, and read all of it.
fn documents_in(dir: &Path) -> u64 {
    let index = WagonIndex::open(dir, schema()).expect("open the copy");
    assert!(index
        .tantivy_index()
        .validate_checksum()
        .unwrap()
        .is_empty());
    index.reader().num_docs()
}

#[test]
fn a_copy_taken_while_merges_run_is_whole() {
    let (live, copies) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let index = WagonIndex::open(live.path(), schema()).unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Every commit makes a small segment, and every few of those a merge.
        scope.spawn(|| {
            for i in 0.. {
                if done.load(Ordering::Relaxed) {
                    return;
                }
                let id = format!("{}", i % 500);
                index.index_doc(&Document::new(&id)).unwrap();
                index.commit().unwrap();
            }
        });
        let taken: Vec<_> = (0..60)
            .map(|round| {
                let copy = copies.path().join(round.to_string());
                let at_least = index.reader().num_docs();
                index.persist(&copy).map(|()| (copy, at_least))
            })
            .collect();
        done.store(true, Ordering::Relaxed);
        for (round, copy) in taken.into_iter().enumerate() {
            let (copy, at_least) = copy.unwrap_or_else(|e| panic!("copy {round}: {e}"));
            assert!(documents_in(&copy) >= at_least, "copy {round} lost some");
        }
    });
}

#[test]
fn a_copy_has_nothing_but_what_it_needs_and_knows_all_of_it() {
    let (live, copies) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let index = WagonIndex::open(live.path(), schema()).unwrap();
    for id in ["a", "b", "a"] {
        index.index_doc(&Document::new(id)).unwrap();
        index.commit().unwrap();
    }
    let copy = copies.path().join("copy");
    index.persist(&copy).unwrap();
    let mut there: Vec<_> = std::fs::read_dir(&copy)
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .filter(|f| f != ".managed.json")
        .collect();
    let known = std::fs::read(copy.join(".managed.json")).unwrap();
    let mut known: Vec<String> = serde_json::from_slice(&known).unwrap();
    there.sort();
    known.sort();
    assert_eq!(there, known);
    assert_eq!(documents_in(&copy), 2);
}
