//! What a document costs in RAM once its body is on disk.
//!
//! `memcost` answers "what does the store cost". This answers the question
//! behind it: **if the bodies go to disk, what is left resident, per
//! document, that cannot be evicted?** That floor is what decides how many
//! documents a machine can hold, and no amount of spilling moves it.
//!
//! Run: `cargo run --release -p kaus-docstore --example spillcost -- 500000 /tmp/spill`

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(not(target_env = "msvc"))]
#[allow(non_upper_case_globals)]
#[export_name = "malloc_conf"]
pub static malloc_conf: &[u8] = b"dirty_decay_ms:1000,muzzy_decay_ms:1000\0";

use kaus_core::store::DocStore;
use kaus_core::DocId;
use kaus_docstore::MemDocStore;

#[cfg(not(target_env = "msvc"))]
fn allocated() -> u64 {
    use tikv_jemalloc_ctl::{epoch, stats};
    epoch::advance().expect("epoch");
    stats::allocated::read().expect("allocated") as u64
}
#[cfg(target_env = "msvc")]
fn allocated() -> u64 {
    0
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(200_000);
    let dir = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "/tmp/spill".into());
    std::fs::create_dir_all(&dir).expect("spill dir");
    let path = std::path::Path::new(&dir).join("bodies");

    let store = MemDocStore::with_spill(&path).expect("spill store");
    let before = allocated();

    for i in 0..n {
        let body = serde_json::json!({
            "id": format!("doc-{i}"),
            "title": "a title of a fairly ordinary length for a document",
            "body": "some words that stand in for the real thing, repeated a little, \
                     so the body is a realistic few hundred bytes rather than a token",
            "owner": format!("user-{}", i % 1000),
            "created_at": 1_700_000_000i64 + i as i64,
            "size": i as i64,
        });
        store
            .put(&DocId::from(format!("doc-{i}")), body, None)
            .expect("put");
    }
    // Push everything that can go to disk, to disk.
    store.compact_bodies().expect("compact");
    let after = allocated();

    let resident = after.saturating_sub(before);
    let on_disk = store.spill_bytes().unwrap_or(0);
    println!();
    println!("  documents          : {n}");
    println!("  resident           : {} MB", resident / 1_048_576);
    println!(
        "  per document       : {} B   <- the floor",
        resident / n as u64
    );
    println!("  spilled to disk    : {} MB", on_disk / 1_048_576);
    println!();
    println!(
        "  at 100M documents  : {:.1} GB resident",
        (resident / n as u64) as f64 * 1e8 / 1073741824.0
    );
    println!(
        "  at 1B documents    : {:.1} GB resident",
        (resident / n as u64) as f64 * 1e9 / 1073741824.0
    );
    println!();
}
