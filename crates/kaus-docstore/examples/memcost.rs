//! What the document store costs in RAM, measured on the real store.
//!
//! Run: `cargo run --release -p kaus-docstore --example memcost -- 500000`
//!
//! Reports the process's physical footprint before and after filling a
//! `MemDocStore`, so the number is the store's own resident cost and not a
//! whole server's. On macOS it reads `footprint(1)`, because `ps -o rss`
//! under-reports by excluding compressed idle pages; on Linux it reads
//! `VmRSS`.
// Measure under the allocator the server actually runs. Without this the
// example reports the system allocator's retained free lists as the store's
// resident cost: the repack that follows dictionary training frees one
// allocation per document, and macOS malloc keeps those pages.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(not(target_env = "msvc"))]
#[allow(non_upper_case_globals)]
#[export_name = "malloc_conf"]
pub static malloc_conf: &[u8] = b"dirty_decay_ms:1000,muzzy_decay_ms:1000\0";

/// Bytes the allocator is currently handing out, which is what a layout
/// costs. Process footprint is the wrong instrument for comparing layouts:
/// jemalloc returns pages on a decay timer, so a delta taken around a short
/// measurement can be noise, or negative. `epoch` refreshes the statistics.
#[cfg(not(target_env = "msvc"))]
fn live_bytes() -> usize {
    use tikv_jemalloc_ctl::{epoch, stats};
    let _ = epoch::advance();
    stats::allocated::read().unwrap_or(0)
}

#[cfg(target_env = "msvc")]
fn live_bytes() -> usize {
    0
}

use kaus_core::store::DocStore;
use kaus_core::DocId;
use kaus_docstore::MemDocStore;

fn footprint_kb() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("footprint")
            .arg("-p")
            .arg(std::process::id().to_string())
            .output();
        if let Ok(o) = out {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("phys_footprint:") {
                    let mut it = rest.split_whitespace();
                    if let (Some(n), Some(u)) = (it.next(), it.next()) {
                        let n: f64 = n.parse().unwrap_or(0.0);
                        return match u {
                            "GB" => (n * 1024.0 * 1024.0) as u64,
                            "MB" => (n * 1024.0) as u64,
                            _ => n as u64,
                        };
                    }
                }
            }
        }
        0
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
            })
            .unwrap_or(0)
    }
}

const LEVELS: [&str; 4] = ["state", "district", "mandal", "village"];

/// ~19 fields of ~354 bytes: the shape that makes a parsed tree expensive.
fn doc(i: usize) -> serde_json::Value {
    serde_json::json!({
        "id": format!("{i}"), "user_id": format!("u{}", i % 1_000_000),
        "name": format!("record {i}"), "state_id": format!("s{}", i % 40),
        "district_id": format!("d{}", i % 800), "mandal_id": format!("m{}", i % 9000),
        "village_id": format!("v{}", i % 60000), "booth_id": format!("b{}", i % 200000),
        "gender": if i.is_multiple_of(2) { "M" } else { "F" }, "age": 18 + (i % 70),
        "score": (i % 1000) as f64 / 10.0, "rank": i % 5000,
        "active": !i.is_multiple_of(5), "verified": i.is_multiple_of(3), "level": LEVELS[i % 4],
        "source": "import", "created_at": 1_600_000_000_000u64 + i as u64 * 1000,
        "updated_at": 1_700_000_000_000u64 + i as u64 * 1000, "version": i % 7,
    })
}

/// Candidate layouts for what a shard holds, so the cost of each is measured
/// rather than argued about.
fn candidates(n: usize, raw: usize) {
    use std::collections::HashMap;

    // (a) id -> version only: the floor, if sources move out of RAM entirely.
    {
        let before = live_bytes();
        let mut m: HashMap<Box<str>, u64> = HashMap::with_capacity(n);
        for i in 0..n {
            m.insert(format!("{i}").into_boxed_str(), i as u64);
        }
        let used = live_bytes() - before;
        report("id -> version only", raw, (used / 1024) as u64, m.len());
    }

    // (b) bodies compressed against a dictionary, swept over level and
    //     dictionary size, so the setting is chosen from numbers.
    let samples: Vec<Vec<u8>> = (0..2000)
        .map(|i| serde_json::to_vec(&doc(i)).unwrap())
        .collect();
    layouts(n, raw);

    for dict_kb in [16usize, 64, 256] {
        let dict = match zstd::dict::from_samples(&samples, dict_kb * 1024) {
            Ok(d) => d,
            Err(e) => {
                println!("  dict {dict_kb} KB: {e}");
                continue;
            }
        };
        for level in [3i32, 6, 10, 15] {
            let enc = zstd::dict::EncoderDictionary::copy(&dict, level);
            let t0 = std::time::Instant::now();
            let mut total = 0usize;
            let probe = n.min(200_000);
            {
                let mut c = zstd::bulk::Compressor::with_prepared_dictionary(&enc).unwrap();
                for i in 0..probe {
                    total += c
                        .compress(&serde_json::to_vec(&doc(i)).unwrap())
                        .unwrap()
                        .len();
                }
            }
            let per_s = probe as f64 / t0.elapsed().as_secs_f64();
            println!(
                "  dict {dict_kb:3} KB  level {level:2}  body {:3} B/doc  compress {:>9.0} docs/s",
                total / probe,
                per_s
            );
        }
    }
}

/// Two layouts for the same compressed bodies, measured the same way in the
/// same process, so the difference between them is the layout and nothing
/// else. (c) is what the store does today: one heap allocation per body, and
/// a fat pointer to it in the record. (d) puts every body in a shared arena
/// and keeps a 12-byte locator instead.
fn layouts(n: usize, raw: usize) {
    use std::collections::HashMap;
    use std::sync::Arc;

    let samples: Vec<Vec<u8>> = (0..2000)
        .map(|i| serde_json::to_vec(&doc(i)).unwrap())
        .collect();
    let dict = match zstd::dict::from_samples(&samples, 64 * 1024) {
        Ok(d) => d,
        Err(e) => {
            println!("  dictionary training failed: {e}");
            return;
        }
    };
    let enc = zstd::dict::EncoderDictionary::copy(&dict, 3);

    // (c) a boxed body per document -- today's shape.
    {
        let before = live_bytes();
        let mut c = zstd::bulk::Compressor::with_prepared_dictionary(&enc).unwrap();
        let mut m: HashMap<Arc<str>, (u64, Box<[u8]>)> = HashMap::with_capacity(n);
        for i in 0..n {
            let body = c.compress(&serde_json::to_vec(&doc(i)).unwrap()).unwrap();
            m.insert(
                Arc::from(format!("{i}").as_str()),
                (i as u64, body.into_boxed_slice()),
            );
        }
        let used = live_bytes() - before;
        report("boxed body per doc", raw, (used / 1024) as u64, m.len());
    }

    // (d) bodies packed into shared arenas, located by (arena, offset, len).
    {
        const ARENA: usize = 8 * 1024 * 1024;
        let before = live_bytes();
        let mut c = zstd::bulk::Compressor::with_prepared_dictionary(&enc).unwrap();
        let mut arenas: Vec<Vec<u8>> = vec![Vec::with_capacity(ARENA)];
        let mut m: HashMap<Arc<str>, (u64, u32, u32, u32)> = HashMap::with_capacity(n);
        for i in 0..n {
            let body = c.compress(&serde_json::to_vec(&doc(i)).unwrap()).unwrap();
            let last = arenas.last_mut().unwrap();
            if last.len() + body.len() > ARENA {
                arenas.push(Vec::with_capacity(ARENA));
            }
            let idx = arenas.len() - 1;
            let arena = arenas.last_mut().unwrap();
            let off = arena.len();
            arena.extend_from_slice(&body);
            m.insert(
                Arc::from(format!("{i}").as_str()),
                (i as u64, idx as u32, off as u32, body.len() as u32),
            );
        }
        let used = live_bytes() - before;
        report("bodies in a slab", raw, (used / 1024) as u64, m.len());
    }
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500_000);
    let raw: usize = (0..1000)
        .map(|i| serde_json::to_vec(&doc(i)).unwrap().len())
        .sum::<usize>()
        / 1000;

    let before = footprint_kb();
    let store = MemDocStore::new();
    for i in 0..n {
        store
            .put(&DocId::from(format!("{i}")), doc(i), None)
            .unwrap();
    }
    let after = footprint_kb();

    let used_kb = after.saturating_sub(before);
    let per_doc = used_kb as f64 * 1024.0 / n as f64;
    println!("documents       : {n}");
    println!(
        "raw source      : {raw} B/doc  ({:.0} MB total)",
        raw as f64 * n as f64 / 1e6
    );
    println!("store resident  : {:.0} MB", used_kb as f64 / 1024.0);
    println!(
        "per document    : {per_doc:.0} B  ({:.2}x raw)",
        per_doc / raw as f64
    );
    // Keep the store alive past the measurement.
    println!("count           : {}", store.count());
    drop(store);

    if std::env::args().any(|a| a == "--candidates") {
        println!("\n-- candidate layouts --");
        candidates(n, raw);
    }
}

fn report(label: &str, raw: usize, used_kb: u64, n: usize) {
    let per_doc = used_kb as f64 * 1024.0 / n as f64;
    println!(
        "{label:22} {:7.0} MB  {per_doc:6.0} B/doc  ({:.2}x raw)",
        used_kb as f64 / 1024.0,
        per_doc / raw as f64
    );
}
