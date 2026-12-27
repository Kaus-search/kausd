//! What the document store costs in RAM, measured on the real store.
//!
//! Run: `cargo run --release -p wagon-docstore --example memcost -- 500000`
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

use wagon_core::store::DocStore;
use wagon_core::DocId;
use wagon_docstore::MemDocStore;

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
    keys(n, raw);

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

/// What the map costs per document, with the body already out of the heap.
///
/// Bodies live in a file now, so a record is a version and a location. The
/// only thing left that scales with the corpus is the key, and today that is
/// an `Arc<str>`: sixteen bytes of pointer in the entry plus a heap allocation
/// carrying a sixteen-byte refcount header and the id's own bytes.
///
/// The alternative is to not keep the id at all and key by a hash of it. The
/// question is what that is actually worth, which is what this measures. A
/// slab allocator looked worth it by the same kind of reasoning and came out
/// worse, so the number decides.
fn keys(n: usize, raw: usize) {
    use std::collections::HashMap;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::Arc;

    /// A version and where the body is: what a record holds once bodies are
    /// in a file.
    type Rec = (u64, u64, u32);

    fn rec(i: usize) -> Rec {
        (i as u64, (i as u64) * 73, 73)
    }

    let hasher = ahash::RandomState::new();
    let hash_of = |id: &str| -> u64 {
        let mut h = hasher.build_hasher();
        h.write(id.as_bytes());
        h.finish()
    };

    // (e) today: the id itself is the key.
    {
        let before = live_bytes();
        let mut m: HashMap<Arc<str>, Rec> = HashMap::with_capacity(n);
        for i in 0..n {
            m.insert(Arc::from(format!("{i}").as_str()), rec(i));
        }
        let used = live_bytes() - before;
        report("id as the key", raw, (used / 1024) as u64, m.len());
    }

    // (f) a 128-bit hash instead, so a collision is not worth reasoning about
    //     and a read needs no verification.
    {
        let before = live_bytes();
        let mut m: HashMap<u128, Rec> = HashMap::with_capacity(n);
        for i in 0..n {
            let id = format!("{i}");
            // Two independent 64-bit hashes stood in for a 128-bit one.
            let a = hash_of(&id) as u128;
            let b = hash_of(&format!("{id}#")) as u128;
            m.insert((a << 64) | b, rec(i));
        }
        let used = live_bytes() - before;
        report(
            "128-bit hash as the key",
            raw,
            (used / 1024) as u64,
            m.len(),
        );
    }

    // (g) a 64-bit hash, which is smaller but needs the id stored with the
    //     body and a verification read on every lookup.
    {
        let before = live_bytes();
        let mut m: HashMap<u64, Rec> = HashMap::with_capacity(n);
        for i in 0..n {
            m.insert(hash_of(&format!("{i}")), rec(i));
        }
        let used = live_bytes() - before;
        report("64-bit hash as the key", raw, (used / 1024) as u64, m.len());
    }

    // (h) and with the record packed too: a 32-bit version, and the offset
    //     and length in one word (40 bits of offset reaches a terabyte of
    //     bodies, 24 bits of length a 16 MB document).
    {
        let before = live_bytes();
        let mut m: HashMap<u64, (u32, u64)> = HashMap::with_capacity(n);
        for i in 0..n {
            let packed = ((i as u64 * 73) << 24) | 73;
            m.insert(hash_of(&format!("{i}")), (i as u32, packed));
        }
        let used = live_bytes() - before;
        report(
            "64-bit hash, packed record",
            raw,
            (used / 1024) as u64,
            m.len(),
        );
    }

    // (i) the absolute floor: one word in, one word out. Not buildable --
    //     there is nowhere to put the version -- but it bounds the rest.
    {
        let before = live_bytes();
        let mut m: HashMap<u64, u64> = HashMap::with_capacity(n);
        for i in 0..n {
            m.insert(hash_of(&format!("{i}")), i as u64);
        }
        let used = live_bytes() - before;
        report(
            "one word to one word (bound)",
            raw,
            (used / 1024) as u64,
            m.len(),
        );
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
