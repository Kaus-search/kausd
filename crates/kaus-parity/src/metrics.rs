//! The comparison metrics.
//!
//! A benchmark harness with a wrong metric is worse than no harness at all, so
//! every function here is defined in prose first, implemented second, and
//! checked against hand-computed values in the tests at the bottom of the file.
//!
//! Throughout, a *ranking* is a list of document ids in the order an engine
//! returned them, best first, with no duplicates.

use std::collections::HashMap;

/// Fraction of the top `k` ids the two rankings have in common, ignoring order.
///
/// The denominator is `min(k, max(len_a, len_b))`, not a flat `k`: when both
/// engines returned fewer than `k` hits because only that many documents match,
/// a perfect agreement must still score 1.0. Two empty rankings agree perfectly.
///
/// Returns a value in `[0, 1]`.
pub fn overlap_at_k(a: &[String], b: &[String], k: usize) -> f64 {
    let top_a: std::collections::HashSet<&String> = a.iter().take(k).collect();
    let top_b: std::collections::HashSet<&String> = b.iter().take(k).collect();
    if top_a.is_empty() && top_b.is_empty() {
        return 1.0;
    }
    let denom = k.min(top_a.len().max(top_b.len()));
    if denom == 0 {
        return 1.0;
    }
    top_a.intersection(&top_b).count() as f64 / denom as f64
}

/// Kendall's tau over the ids that appear in **both** rankings.
///
/// Documents only one engine returned carry no information about relative
/// order, so they are dropped; the metric answers "of the documents both
/// engines agreed to return, how often do they agree which comes first?".
///
/// Positions within a ranking are distinct, so after the intersection there are
/// no tied ranks and tau-b degenerates to tau-a:
///
/// ```text
/// tau = (concordant - discordant) / (n * (n - 1) / 2)
/// ```
///
/// `None` when fewer than two ids are common to both rankings: a correlation
/// over one point is not defined, and reporting 0.0 or 1.0 there would be a
/// fabricated number.
pub fn kendall_tau(a: &[String], b: &[String]) -> Option<f64> {
    let rank_b: HashMap<&String, usize> = b.iter().enumerate().map(|(i, id)| (id, i)).collect();
    // Pairs of (rank in a, rank in b), in a's order.
    let pairs: Vec<(usize, usize)> = a
        .iter()
        .enumerate()
        .filter_map(|(i, id)| rank_b.get(id).map(|&j| (i, j)))
        .collect();
    let n = pairs.len();
    if n < 2 {
        return None;
    }
    let mut concordant = 0i64;
    let mut discordant = 0i64;
    for i in 0..n {
        for j in (i + 1)..n {
            // pairs are in ascending order of the first component by
            // construction, so only the second decides the sign.
            if pairs[j].1 > pairs[i].1 {
                concordant += 1;
            } else {
                discordant += 1;
            }
        }
    }
    let total = (n * (n - 1) / 2) as f64;
    Some((concordant - discordant) as f64 / total)
}

/// Normalised discounted cumulative gain of `candidate` judged against
/// `reference`, at cut-off `k`.
///
/// The reference engine's own order supplies the relevance labels: the id the
/// reference put first has gain `k`, the one it put second `k - 1`, down to
/// gain `1` for the id at position `k - 1`. Anything the reference did not
/// return in its top `k` has gain `0`.
///
/// ```text
/// DCG@k(order) = sum over i in 0..k of  gain(order[i]) / log2(i + 2)
/// NDCG@k       = DCG@k(candidate) / DCG@k(reference)
/// ```
///
/// Note what this does *not* mean: neither engine is ground truth. An NDCG of
/// 0.9 says the two rankings are close, not that either is correct.
///
/// Returns 1.0 when the reference returned nothing (nothing to disagree
/// about), and 0.0 when the reference returned something and the candidate
/// found none of it.
pub fn ndcg_at_k(candidate: &[String], reference: &[String], k: usize) -> f64 {
    let gains: HashMap<&String, f64> = reference
        .iter()
        .take(k)
        .enumerate()
        .map(|(i, id)| (id, (k - i) as f64))
        .collect();
    let dcg = |order: &[String]| -> f64 {
        order
            .iter()
            .take(k)
            .enumerate()
            .map(|(i, id)| {
                let gain = gains.get(id).copied().unwrap_or(0.0);
                gain / ((i + 2) as f64).log2()
            })
            .sum()
    };
    let ideal = dcg(reference);
    if ideal <= 0.0 {
        return 1.0;
    }
    dcg(candidate) / ideal
}

/// Nearest-rank percentile of an already-sorted sample.
///
/// `p` is in `[0, 100]`. The value returned is always one of the observations,
/// never an interpolation between two of them: with a few hundred samples an
/// interpolated p99 invents a number that was never measured.
///
/// `index = ceil(p / 100 * n) - 1`, clamped to `0 ..= n - 1`.
pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len();
    let rank = (p / 100.0 * n as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(n - 1);
    Some(sorted[idx])
}

/// Sort a sample in place, NaN last, so [`percentile`] can read it.
pub fn sorted_sample(mut xs: Vec<f64>) -> Vec<f64> {
    xs.sort_by(|a, b| a.total_cmp(b));
    xs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    fn close(a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() <= tol, "expected {b}, got {a}");
    }

    // ------------------------------------------------------------ overlap ---

    #[test]
    fn overlap_of_identical_rankings_is_one() {
        let a = ids(&["a", "b", "c"]);
        assert_eq!(overlap_at_k(&a, &a, 10), 1.0);
        assert_eq!(overlap_at_k(&a, &a, 3), 1.0);
    }

    #[test]
    fn overlap_ignores_order() {
        let a = ids(&["a", "b", "c"]);
        let b = ids(&["c", "b", "a"]);
        assert_eq!(overlap_at_k(&a, &b, 3), 1.0);
    }

    #[test]
    fn overlap_counts_only_the_shared_ids() {
        // Two of five shared: a, b. Denominator is 5.
        let a = ids(&["a", "b", "c", "d", "e"]);
        let b = ids(&["a", "b", "x", "y", "z"]);
        close(overlap_at_k(&a, &b, 5), 0.4, 1e-12);
    }

    #[test]
    fn overlap_cuts_at_k() {
        // At k = 2 only a and b are considered on each side: full agreement.
        let a = ids(&["a", "b", "c", "d"]);
        let b = ids(&["b", "a", "z", "y"]);
        assert_eq!(overlap_at_k(&a, &b, 2), 1.0);
    }

    #[test]
    fn overlap_denominator_is_the_longer_short_ranking() {
        // Three hits against one hit, one shared: 1 / 3, not 1 / 10.
        let a = ids(&["a", "b", "c"]);
        let b = ids(&["a"]);
        close(overlap_at_k(&a, &b, 10), 1.0 / 3.0, 1e-12);
    }

    #[test]
    fn overlap_of_two_empty_rankings_is_one() {
        assert_eq!(overlap_at_k(&[], &[], 10), 1.0);
    }

    #[test]
    fn overlap_of_empty_against_nonempty_is_zero() {
        assert_eq!(overlap_at_k(&[], &ids(&["a"]), 10), 0.0);
    }

    // ------------------------------------------------------- kendall tau ---

    #[test]
    fn tau_of_an_identical_ranking_is_one() {
        let a = ids(&["a", "b", "c", "d"]);
        assert_eq!(kendall_tau(&a, &a), Some(1.0));
    }

    #[test]
    fn tau_of_a_reversed_ranking_is_minus_one() {
        // 3 pairs, all discordant: (0 - 3) / 3 = -1.
        let a = ids(&["a", "b", "c"]);
        let b = ids(&["c", "b", "a"]);
        assert_eq!(kendall_tau(&a, &b), Some(-1.0));
    }

    #[test]
    fn tau_of_one_adjacent_swap_in_four() {
        // a=[a,b,c,d] b=[a,c,b,d]. 6 pairs; only (b,c) is discordant.
        // (5 - 1) / 6 = 0.666...
        let a = ids(&["a", "b", "c", "d"]);
        let b = ids(&["a", "c", "b", "d"]);
        close(kendall_tau(&a, &b).unwrap(), 4.0 / 6.0, 1e-12);
    }

    #[test]
    fn tau_of_a_moved_head_in_four() {
        // a=[a,b,c,d] b=[d,a,b,c]. d moved from last to first, so the three
        // pairs involving d flip: (3 - 3) / 6 = 0.
        let a = ids(&["a", "b", "c", "d"]);
        let b = ids(&["d", "a", "b", "c"]);
        close(kendall_tau(&a, &b).unwrap(), 0.0, 1e-12);
    }

    #[test]
    fn tau_uses_only_the_shared_ids() {
        // Shared: a, b, c — in the same relative order on both sides.
        let a = ids(&["a", "x", "b", "y", "c"]);
        let b = ids(&["a", "b", "z", "c"]);
        assert_eq!(kendall_tau(&a, &b), Some(1.0));
    }

    #[test]
    fn tau_is_undefined_below_two_shared_ids() {
        assert_eq!(kendall_tau(&ids(&["a"]), &ids(&["a"])), None);
        assert_eq!(kendall_tau(&ids(&["a", "b"]), &ids(&["c", "d"])), None);
        assert_eq!(kendall_tau(&[], &[]), None);
    }

    // --------------------------------------------------------------- ndcg ---

    #[test]
    fn ndcg_of_an_identical_ranking_is_one() {
        let a = ids(&["a", "b", "c"]);
        close(ndcg_at_k(&a, &a, 3), 1.0, 1e-12);
    }

    #[test]
    fn ndcg_of_a_reversed_ranking_of_three() {
        // reference [a,b,c] at k=3 gives gains a=3, b=2, c=1.
        // IDCG = 3/log2(2) + 2/log2(3) + 1/log2(4)
        //      = 3/1 + 2/1.584962500721156 + 1/2
        //      = 3 + 1.2618595071429148 + 0.5 = 4.761859507142915
        // candidate [c,b,a]:
        // DCG  = 1/1 + 2/1.584962500721156 + 3/2
        //      = 1 + 1.2618595071429148 + 1.5 = 3.7618595071429148
        // NDCG = 3.7618595071429148 / 4.761859507142915 = 0.7899980...
        let reference = ids(&["a", "b", "c"]);
        let candidate = ids(&["c", "b", "a"]);
        close(ndcg_at_k(&candidate, &reference, 3), 0.789998, 1e-5);
    }

    #[test]
    fn ndcg_of_a_disjoint_ranking_is_zero() {
        let reference = ids(&["a", "b", "c"]);
        let candidate = ids(&["x", "y", "z"]);
        assert_eq!(ndcg_at_k(&candidate, &reference, 3), 0.0);
    }

    #[test]
    fn ndcg_of_one_adjacent_swap_at_the_head() {
        // reference [a,b] at k=2: gains a=2, b=1.
        // IDCG = 2/log2(2) + 1/log2(3) = 2 + 0.6309297535714574 = 2.6309297535714574
        // candidate [b,a]: DCG = 1/1 + 2/1.584962500721156
        //                      = 1 + 1.2618595071429148 = 2.2618595071429148
        // NDCG = 2.2618595071429148 / 2.6309297535714574 = 0.8597187...
        let reference = ids(&["a", "b"]);
        let candidate = ids(&["b", "a"]);
        close(ndcg_at_k(&candidate, &reference, 2), 0.859719, 1e-5);
    }

    #[test]
    fn ndcg_ignores_candidate_hits_the_reference_never_returned() {
        // reference [a,b,c] k=3. candidate [a,x,b]: gains 3, 0, 2.
        // DCG = 3/1 + 0/1.584962500721156 + 2/2 = 4.0
        // IDCG = 4.761859507142915  =>  0.8400072...
        let reference = ids(&["a", "b", "c"]);
        let candidate = ids(&["a", "x", "b"]);
        close(
            ndcg_at_k(&candidate, &reference, 3),
            4.0 / 4.761859507142915,
            1e-9,
        );
        close(ndcg_at_k(&candidate, &reference, 3), 0.840007, 1e-5);
    }

    #[test]
    fn ndcg_against_an_empty_reference_is_one() {
        assert_eq!(ndcg_at_k(&ids(&["a"]), &[], 10), 1.0);
    }

    // --------------------------------------------------------- percentile ---

    #[test]
    fn percentiles_use_nearest_rank() {
        // n = 10, values 1..=10.
        let xs: Vec<f64> = (1..=10).map(|v| v as f64).collect();
        // ceil(0.50 * 10) = 5 -> index 4 -> 5.0
        assert_eq!(percentile(&xs, 50.0), Some(5.0));
        // ceil(0.95 * 10) = 10 -> index 9 -> 10.0
        assert_eq!(percentile(&xs, 95.0), Some(10.0));
        // ceil(0.99 * 10) = 10 -> index 9 -> 10.0
        assert_eq!(percentile(&xs, 99.0), Some(10.0));
        // ceil(0.10 * 10) = 1 -> index 0 -> 1.0
        assert_eq!(percentile(&xs, 10.0), Some(1.0));
    }

    #[test]
    fn percentile_of_a_single_sample_is_that_sample() {
        assert_eq!(percentile(&[7.0], 99.0), Some(7.0));
        assert_eq!(percentile(&[7.0], 0.0), Some(7.0));
    }

    #[test]
    fn percentile_of_nothing_is_nothing() {
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn percentile_on_a_hundred_samples_picks_the_named_rank() {
        let xs: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        assert_eq!(percentile(&xs, 50.0), Some(50.0));
        assert_eq!(percentile(&xs, 95.0), Some(95.0));
        assert_eq!(percentile(&xs, 99.0), Some(99.0));
    }

    #[test]
    fn sorted_sample_orders_ascending() {
        assert_eq!(sorted_sample(vec![3.0, 1.0, 2.0]), vec![1.0, 2.0, 3.0]);
    }
}
