//! The table ADR 0004 asks for: recall beside latency, measured not claimed.
//!
//! Run it with
//!
//! ```text
//! cargo test -p wagon-query --release --test hnsw_recall -- --nocapture --ignored
//! ```
//!
//! and it prints the figures in `docs/vector-search.md`. It is `#[ignore]`d
//! because it is a measurement and takes a minute, not because it is
//! optional: the numbers in the documentation come from here and nowhere
//! else.

use std::time::Instant;

use wagon_core::schema::Similarity;
use wagon_query::hnsw::{Hnsw, Point};

fn corpus(n: usize, dims: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) as f64 / (1u64 << 53) as f64) as f32 - 0.5
    };
    (0..n)
        .map(|_| {
            let v: Vec<f32> = (0..dims).map(|_| next()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
            v.into_iter().map(|x| x / norm).collect()
        })
        .collect()
}

fn brute(vectors: &[Vec<f32>], query: &[f32], k: usize) -> Vec<u32> {
    let mut all: Vec<(u32, f32)> = vectors
        .iter()
        .enumerate()
        .map(|(i, v)| (i as u32, Similarity::Cosine.score(v, query)))
        .collect();
    all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    all.into_iter().take(k).map(|(i, _)| i).collect()
}

/// Vectors in clusters, which is what a real embedding corpus looks like:
/// an intrinsic dimension far below the ambient one.
fn clustered(n: usize, dims: usize, clusters: usize, seed: u64) -> Vec<Vec<f32>> {
    let centres = corpus(clusters, dims, seed);
    let mut state = seed.wrapping_mul(6364136223846793005) | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) as f64 / (1u64 << 53) as f64) as f32 - 0.5
    };
    (0..n)
        .map(|i| {
            let c = &centres[i % clusters];
            let v: Vec<f32> = c.iter().map(|x| x + next() * 0.25).collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
            v.into_iter().map(|x| x / norm).collect()
        })
        .collect()
}

#[test]
#[ignore = "a measurement; run with --ignored --nocapture"]
fn clustered_data_is_what_real_embeddings_look_like() {
    let (n, dims) = (20_000usize, 64usize);
    let vs = clustered(n, dims, 200, 0x243F);
    let qs = clustered(50, dims, 200, 0x9999);
    let pts: Vec<Point<'_>> = vs
        .iter()
        .enumerate()
        .map(|(i, v)| Point {
            doc: i as u32,
            vector: v,
        })
        .collect();
    let g = Hnsw::build(pts, dims, Similarity::Cosine);
    let truth: Vec<Vec<u32>> = qs.iter().map(|q| brute(&vs, q, 10)).collect();
    println!("\n  CLUSTERED n={n} dims={dims}, 200 clusters");
    for &ef in &[16usize, 32, 64, 128] {
        let mut found = 0;
        for (q, want) in qs.iter().zip(&truth) {
            let got: Vec<u32> = g.search(q, 10, ef).into_iter().map(|(d, _)| d).collect();
            found += want.iter().filter(|t| got.contains(t)).count();
        }
        println!(
            "    ef={ef:<4} recall@10 = {:.3}",
            found as f64 / (qs.len() * 10) as f64
        );
    }
    let q = &qs[0];
    let mut all: Vec<f32> = vs.iter().map(|v| Similarity::Cosine.score(v, q)).collect();
    all.sort_by(|a, b| b.total_cmp(a));
    println!(
        "    similarity: 1st={:.4} 10th={:.4} 1000th={:.4} median={:.4}",
        all[0],
        all[9],
        all[999],
        all[n / 2]
    );
}

#[test]
#[ignore = "a measurement; run with --ignored --nocapture"]
fn recall_and_latency_against_brute_force() {
    const K: usize = 10;
    const QUERIES: usize = 200;

    println!();
    println!("  vectors  dims   ef   recall@10   graph      scan     speedup");
    println!("  ------------------------------------------------------------");

    for &(n, dims) in &[(10_000usize, 64usize), (50_000, 64), (50_000, 256)] {
        let vectors = corpus(n, dims, 0x243F_6A88_85A3_08D3);
        let queries = corpus(QUERIES, dims, 0x1357_9BDF_2468_ACE0);

        let points: Vec<Point<'_>> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        let built = Instant::now();
        let g = Hnsw::build(points, dims, Similarity::Cosine);
        let build_ms = built.elapsed().as_secs_f64() * 1e3;

        let truth: Vec<Vec<u32>> = queries.iter().map(|q| brute(&vectors, q, K)).collect();

        for &ef in &[32usize, 64, 128] {
            let start = Instant::now();
            let mut found = 0usize;
            for (q, want) in queries.iter().zip(&truth) {
                let got: Vec<u32> = g.search(q, K, ef).into_iter().map(|(d, _)| d).collect();
                found += want.iter().filter(|t| got.contains(t)).count();
            }
            let graph_us = start.elapsed().as_secs_f64() * 1e6 / QUERIES as f64;

            let start = Instant::now();
            for q in &queries {
                std::hint::black_box(brute(&vectors, q, K));
            }
            let scan_us = start.elapsed().as_secs_f64() * 1e6 / QUERIES as f64;

            let recall = found as f64 / (QUERIES * K) as f64;
            println!(
                "  {n:>7}  {dims:>4}  {ef:>3}      {recall:.3}   {graph_us:>7.0}us {scan_us:>7.0}us   {:>5.0}x",
                scan_us / graph_us.max(1e-9)
            );
        }
        println!("            build: {build_ms:.0} ms for {n} vectors of {dims}");
    }
    println!();
}

#[test]
#[ignore = "a measurement; run with --ignored --nocapture"]
fn how_long_does_a_build_take() {
    use std::time::Instant;
    println!();
    for &(n, dims) in &[(5_000usize, 64usize), (20_000, 64), (50_000, 64)] {
        let vs = corpus(n, dims, 0x243F);
        let pts: Vec<Point<'_>> = vs
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        let t = Instant::now();
        let g = Hnsw::build(pts, dims, Similarity::Cosine);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "    {n:>6} vectors of {dims}: {ms:>8.0} ms  ({:.0} vectors/sec, {} nodes)",
            n as f64 / (ms / 1e3),
            g.len()
        );
    }
    println!();
}
