//! Comparing one case's two results, and deciding whether it passed.

use serde::Serialize;
use serde_json::Value;

use crate::engines::Hits;
use crate::metrics::{kendall_tau, ndcg_at_k, overlap_at_k};
use crate::suite::{AggShape, Case, Compare};
use crate::thresholds::Thresholds;

/// Latency summary for one engine on one case, in milliseconds.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Latency {
    pub samples: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Outcome {
    pub name: String,
    pub shape: String,
    pub compare: String,
    pub note: Option<String>,

    pub wagon_total: u64,
    pub os_total: u64,
    pub wagon_returned: usize,
    pub os_returned: usize,

    /// Set for every case that returns hits.
    pub overlap_10: Option<f64>,
    pub overlap_50: Option<f64>,
    pub kendall_tau: Option<f64>,
    pub ndcg_10: Option<f64>,

    /// Set for `ExactSet` and `ExactOrder` cases.
    pub exact: Option<bool>,
    /// Set for `Agg` cases.
    pub aggs_equal: Option<bool>,

    /// How many of the hits each engine returned carry a score equal to
    /// another returned hit's. Tied scores are the single biggest source of
    /// apparent ranking disagreement that is not a ranking disagreement.
    pub wagon_tied_hits: usize,
    pub os_tied_hits: usize,
    /// True when the two engines returned the same ids in the same order only
    /// after tied scores were put in a canonical order — that is, when the
    /// *only* difference was which of two equally-scoring documents came
    /// first.
    pub differs_only_by_tie_break: bool,
    /// True when the page ends inside a run of equal scores, so which
    /// documents made the page is arbitrary on both sides and a low overlap
    /// says nothing about ranking.
    pub cut_off_inside_a_score_tie: bool,

    /// What differed, in words, when something did.
    pub differences: Vec<String>,
    /// Why the case failed its thresholds, when it did.
    pub failures: Vec<String>,

    /// Single client, one request in flight.
    pub wagon_latency: Option<Latency>,
    pub os_latency: Option<Latency>,
    /// Under `--concurrency N` clients, one engine loaded at a time.
    pub wagon_latency_concurrent: Option<Latency>,
    pub os_latency_concurrent: Option<Latency>,

    /// The two request bodies, verbatim. A reader who doubts a number should
    /// be able to replay the exact request that produced it.
    pub wagon_query: Value,
    pub os_query: Value,
}

impl Outcome {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Compare one case's two results and apply the thresholds.
pub fn compare(case: &Case, wagon: &Hits, os: &Hits, t: &Thresholds) -> Outcome {
    let mut out = Outcome {
        name: case.name.clone(),
        shape: case.shape.to_string(),
        compare: match &case.compare {
            Compare::ExactSet => "exact-set".into(),
            Compare::ExactOrder => "exact-order".into(),
            Compare::Rank => "rank".into(),
            Compare::CollapseGroups { .. } => "collapse-groups".into(),
            Compare::Agg(_) => "aggregation".into(),
        },
        note: case.note.clone(),
        wagon_total: wagon.total,
        os_total: os.total,
        wagon_returned: wagon.ids.len(),
        os_returned: os.ids.len(),
        wagon_query: case.wagon.clone(),
        os_query: case.os.clone(),
        wagon_tied_hits: tied_hits(&wagon.scores),
        os_tied_hits: tied_hits(&os.scores),
        cut_off_inside_a_score_tie: cut_off_in_a_tie(wagon) || cut_off_in_a_tie(os),
        ..Default::default()
    };

    // The two lists the rank metrics are computed over.
    //
    // For a scored case these are not the ids as returned but the ids put in a
    // canonical order within each run of equal scores (score descending, then
    // id ascending). Without that, two engines that agree completely on
    // relevance still score tau = -1 when they return two equally-scoring
    // documents in opposite order — Wagon breaks ties on the document id,
    // Lucene on internal document order — and the harness would report a
    // ranking disagreement where there is none. The raw difference is not
    // discarded: it is reported as `differs_only_by_tie_break`.
    let (ka, oa) = match &case.compare {
        Compare::Rank | Compare::CollapseGroups { .. } => {
            let ka = canonical_order(&wagon.ids, &wagon.scores);
            let oa = canonical_order(&os.ids, &os.scores);
            out.differs_only_by_tie_break = wagon.ids != os.ids && ka == oa;
            (ka, oa)
        }
        _ => (wagon.ids.clone(), os.ids.clone()),
    };

    // Rank metrics are informative for every case that returns hits, even the
    // exact ones — if an exact case fails, the overlap says how badly.
    if !ka.is_empty() || !oa.is_empty() {
        out.overlap_10 = Some(overlap_at_k(&ka, &oa, 10));
        out.overlap_50 = Some(overlap_at_k(&ka, &oa, 50));
        out.kendall_tau = kendall_tau(&ka, &oa);
        out.ndcg_10 = Some(ndcg_at_k(&ka, &oa, 10));
    }

    let waived = t.waive.iter().any(|w| w == &case.name);

    match &case.compare {
        Compare::ExactSet => {
            let mut a = wagon.ids.clone();
            let mut b = os.ids.clone();
            a.sort();
            b.sort();
            let same_set = a == b;
            let same_total = wagon.total == os.total;
            if !same_total {
                out.differences.push(format!(
                    "total differs: wagon {} vs opensearch {}",
                    wagon.total, os.total
                ));
            }
            if !same_set {
                out.differences.push(set_difference(&a, &b));
            }
            // The whole-set fingerprint: an exact aggregate over every
            // matching document, not just the page that was returned.
            let mut fp = Vec::new();
            compare_aggs(
                &[("_fingerprint".to_string(), AggShape::Stats)],
                &wagon.aggs,
                &os.aggs,
                "",
                &mut fp,
            );
            let fingerprint_matches = fp.is_empty();
            if !fingerprint_matches {
                out.differences.push(format!(
                    "the two matching sets differ beyond the returned page: {}",
                    fp.join("; ")
                ));
            }
            out.exact = Some(same_set && same_total && fingerprint_matches);
            if t.filter_only_must_match_exactly
                && !(same_set && same_total && fingerprint_matches)
                && !waived
            {
                out.failures
                    .push("filter-only result sets must match exactly".into());
            }
        }
        Compare::ExactOrder => {
            let same = wagon.ids == os.ids;
            let same_total = wagon.total == os.total;
            out.exact = Some(same && same_total);
            if !same_total {
                out.differences.push(format!(
                    "total differs: wagon {} vs opensearch {}",
                    wagon.total, os.total
                ));
            }
            if !same {
                out.differences.push(order_difference(&wagon.ids, &os.ids));
            }
            if t.ordered_results_must_match_exactly && !(same && same_total) && !waived {
                out.failures
                    .push("fully ordered results must match position for position".into());
            }
        }
        Compare::CollapseGroups { key } => {
            // The point of a collapse is one hit per group, so the groups are
            // what gets compared. Which document represents a group is decided
            // by the sort, and when several documents in a group have exactly
            // the same score the two engines break that tie differently — so
            // comparing the representatives' ids would report a difference
            // that collapse never promised to avoid.
            let ka = group_keys(wagon, key);
            let oa = group_keys(os, key);
            let wagon_unique = ka.iter().collect::<std::collections::HashSet<_>>().len();
            let os_unique = oa.iter().collect::<std::collections::HashSet<_>>().len();
            if wagon_unique != ka.len() || os_unique != oa.len() {
                out.differences.push(format!(
                    "a collapsed page repeated a group key: wagon returned {} hits over {} \
                     distinct keys, opensearch {} over {}",
                    ka.len(),
                    wagon_unique,
                    oa.len(),
                    os_unique
                ));
            }
            out.overlap_10 = Some(overlap_at_k(&ka, &oa, 10));
            out.overlap_50 = Some(overlap_at_k(&ka, &oa, 50));
            out.kendall_tau = kendall_tau(&ka, &oa);
            out.ndcg_10 = Some(ndcg_at_k(&ka, &oa, 10));
            if ka != oa {
                out.differences.push(format!(
                    "group key order differs: wagon {ka:?} vs opensearch {oa:?}"
                ));
            }
            if !waived {
                check_rank_thresholds(&mut out, t);
            }
        }
        Compare::Rank => {
            // A scored case has no single right answer, so disagreement is
            // recorded as a difference rather than only as a threshold miss.
            // Without this a waived case — one whose divergence is known and
            // written up — would show nothing at all in the report's list of
            // things that differed, which is precisely the list a reader
            // checks first.
            if out.wagon_total != os.total {
                out.differences.push(format!(
                    "matched a different number of documents: wagon {} vs opensearch {}",
                    wagon.total, os.total
                ));
            }
            if let Some(v) = out.overlap_50 {
                if v < 1.0 {
                    out.differences.push(format!(
                        "the top {} differ: overlap@50 {v:.3}, overlap@10 {}, tau {}",
                        ka.len().max(oa.len()),
                        out.overlap_10
                            .map(|x| format!("{x:.3}"))
                            .unwrap_or_else(|| "n/a".into()),
                        out.kendall_tau
                            .map(|x| format!("{x:.3}"))
                            .unwrap_or_else(|| "n/a".into()),
                    ));
                }
            }
            if !waived {
                check_rank_thresholds(&mut out, t);
            }
        }
        Compare::Agg(specs) => {
            let mut diffs = Vec::new();
            compare_aggs(specs, &wagon.aggs, &os.aggs, "", &mut diffs);
            out.aggs_equal = Some(diffs.is_empty());
            out.differences.extend(diffs.iter().cloned());
            if t.aggregations_must_match && !diffs.is_empty() && !waived {
                out.failures
                    .push("aggregation results must match exactly".into());
            }
        }
    }

    if waived && !out.differences.is_empty() {
        out.differences.push(
            "case is waived in the threshold file; the difference is recorded, not gated".into(),
        );
    }
    out
}

/// Apply the rank-agreement floors to whatever metrics the outcome carries.
fn check_rank_thresholds(out: &mut Outcome, t: &Thresholds) {
    // A page that ends inside a run of equal scores contains an arbitrary
    // subset of the tied documents on each engine. Gating on overlap there
    // would be gating on a coin toss, so the condition is recorded and
    // reported instead.
    if out.cut_off_inside_a_score_tie {
        return;
    }
    if let Some(v) = out.overlap_10 {
        if v < t.min_overlap_at_10 {
            out.failures.push(format!(
                "overlap@10 {v:.3} below the threshold {:.3}",
                t.min_overlap_at_10
            ));
        }
    }
    if let Some(v) = out.overlap_50 {
        if v < t.min_overlap_at_50 {
            out.failures.push(format!(
                "overlap@50 {v:.3} below the threshold {:.3}",
                t.min_overlap_at_50
            ));
        }
    }
    if let Some(v) = out.ndcg_10 {
        if v < t.min_ndcg_at_10 {
            out.failures.push(format!(
                "ndcg@10 {v:.3} below the threshold {:.3}",
                t.min_ndcg_at_10
            ));
        }
    }
    if let Some(v) = out.kendall_tau {
        if v < t.min_kendall_tau {
            out.failures.push(format!(
                "kendall tau {v:.3} below the threshold {:.3}",
                t.min_kendall_tau
            ));
        }
    }
}

/// Ids reordered so that within every run of exactly equal scores they are in
/// ascending id order. Documents with different scores keep their relative
/// order, so this changes nothing a ranking actually decided.
fn canonical_order(ids: &[String], scores: &[f64]) -> Vec<String> {
    if ids.len() != scores.len() {
        return ids.to_vec();
    }
    let mut pairs: Vec<(usize, &String)> = ids.iter().enumerate().collect();
    pairs.sort_by(|(i, a), (j, b)| scores[*j].total_cmp(&scores[*i]).then_with(|| a.cmp(b)));
    pairs.into_iter().map(|(_, id)| id.clone()).collect()
}

/// How many returned hits share a score with another returned hit.
fn tied_hits(scores: &[f64]) -> usize {
    let mut counts: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    for s in scores {
        *counts.entry(s.to_bits()).or_default() += 1;
    }
    counts.values().filter(|n| **n > 1).sum()
}

/// True when the page is full, there are more matches than fit, and the last
/// score on the page is shared — so which documents made the page is decided
/// by a tie-break, not by relevance.
fn cut_off_in_a_tie(h: &Hits) -> bool {
    let Some(last) = h.scores.last() else {
        return false;
    };
    if h.scores.len() < 2 || (h.total as usize) <= h.ids.len() {
        return false;
    }
    h.scores
        .iter()
        .filter(|s| s.to_bits() == last.to_bits())
        .count()
        > 1
}

/// The collapse key of each returned hit, read from its `_source`.
fn group_keys(h: &Hits, key: &str) -> Vec<String> {
    h.sources
        .iter()
        .map(|s| match s.get(key) {
            Some(Value::String(v)) => v.clone(),
            Some(other) => other.to_string(),
            None => "<missing>".to_string(),
        })
        .collect()
}

fn set_difference(a: &[String], b: &[String]) -> String {
    let sa: std::collections::BTreeSet<&String> = a.iter().collect();
    let sb: std::collections::BTreeSet<&String> = b.iter().collect();
    let only_wagon: Vec<&&String> = sa.difference(&sb).take(5).collect();
    let only_os: Vec<&&String> = sb.difference(&sa).take(5).collect();
    format!(
        "{} ids only in wagon (e.g. {:?}), {} only in opensearch (e.g. {:?})",
        sa.difference(&sb).count(),
        only_wagon,
        sb.difference(&sa).count(),
        only_os
    )
}

fn order_difference(a: &[String], b: &[String]) -> String {
    for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        if x != y {
            return format!("first divergence at position {i}: wagon {x:?}, opensearch {y:?}");
        }
    }
    format!(
        "same prefix, different lengths: wagon returned {}, opensearch {}",
        a.len(),
        b.len()
    )
}

// ------------------------------------------------------------ aggregations ---

fn compare_aggs(
    specs: &[(String, AggShape)],
    wagon: &Value,
    os: &Value,
    prefix: &str,
    diffs: &mut Vec<String>,
) {
    for (name, shape) in specs {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let k = &wagon[name];
        let o = &os[name];
        if k.is_null() || o.is_null() {
            diffs.push(format!(
                "{path}: missing on {}",
                if k.is_null() { "wagon" } else { "opensearch" }
            ));
            continue;
        }
        match shape {
            AggShape::Terms => {
                let a = terms_buckets(k);
                let b = terms_buckets(o);
                if a != b {
                    diffs.push(format!(
                        "{path}: terms buckets differ\n  wagon:       {a:?}\n  opensearch: {b:?}"
                    ));
                }
            }
            AggShape::Range => {
                let a = range_buckets(k);
                let b = range_buckets(o);
                if a != b {
                    diffs.push(format!(
                        "{path}: range buckets differ\n  wagon:       {a:?}\n  opensearch: {b:?}"
                    ));
                }
            }
            AggShape::SingleValue => {
                let a = k["value"].as_f64();
                let b = o["value"].as_f64();
                if !num_eq(a, b) {
                    diffs.push(format!(
                        "{path}: value differs: wagon {a:?}, opensearch {b:?}"
                    ));
                }
            }
            AggShape::Stats => {
                for field in ["count", "min", "max", "sum", "avg"] {
                    let a = k[field].as_f64();
                    let b = o[field].as_f64();
                    if !num_eq(a, b) {
                        diffs.push(format!(
                            "{path}.{field} differs: wagon {a:?}, opensearch {b:?}"
                        ));
                    }
                }
            }
            AggShape::Filter(children) => {
                let a = k["doc_count"].as_u64();
                let b = o["doc_count"].as_u64();
                if a != b {
                    diffs.push(format!(
                        "{path}.doc_count differs: wagon {a:?}, opensearch {b:?}"
                    ));
                }
                compare_aggs(children, k, o, &path, diffs);
            }
        }
    }
}

/// `(key, doc_count)` pairs. Both engines order by count descending then key
/// ascending, so the list is compared in the order it arrived — if the orders
/// disagree, that is itself a difference worth reporting.
fn terms_buckets(v: &Value) -> Vec<(String, u64)> {
    v["buckets"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|b| (key_string(&b["key"]), b["doc_count"].as_u64().unwrap_or(0)))
                .collect()
        })
        .unwrap_or_default()
}

/// `(from, to, doc_count)`. Compared on the numeric bounds, not the key
/// string: Wagon renders the bucket key as `*-20` and OpenSearch as `*-20.0`,
/// which is a formatting difference, not a result difference.
fn range_buckets(v: &Value) -> Vec<(Option<String>, Option<String>, u64)> {
    v["buckets"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|b| {
                    (
                        b.get("from")
                            .and_then(|x| x.as_f64())
                            .map(|f| format!("{f}")),
                        b.get("to").and_then(|x| x.as_f64()).map(|f| format!("{f}")),
                        b["doc_count"].as_u64().unwrap_or(0),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn key_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Floats from two engines are equal when they are within 1e-6 relative, or
/// 1e-9 absolute for values near zero. Both engines sum in a different order,
/// so demanding bit equality of a `sum` over 50 000 doubles would fail for a
/// reason that has nothing to do with search.
fn num_eq(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            if x == y {
                return true;
            }
            let scale = x.abs().max(y.abs());
            (x - y).abs() <= 1e-9 + 1e-6 * scale
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ids(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn canonical_order_only_reorders_within_equal_scores() {
        // b and c tie at 2.0; a is strictly better and d strictly worse, so
        // only the b/c pair may move, and it moves into id order.
        let order = ids(&["a", "c", "b", "d"]);
        let scores = vec![3.0, 2.0, 2.0, 1.0];
        assert_eq!(canonical_order(&order, &scores), ids(&["a", "b", "c", "d"]));
    }

    #[test]
    fn canonical_order_leaves_a_strictly_decreasing_ranking_alone() {
        let order = ids(&["z", "y", "x"]);
        let scores = vec![3.0, 2.0, 1.0];
        assert_eq!(canonical_order(&order, &scores), order);
    }

    #[test]
    fn canonical_order_of_an_all_tied_page_is_id_order() {
        let order = ids(&["p6", "p12", "p3"]);
        let scores = vec![1.5, 1.5, 1.5];
        assert_eq!(canonical_order(&order, &scores), ids(&["p12", "p3", "p6"]));
    }

    #[test]
    fn tied_hits_counts_every_hit_in_a_tie_not_the_ties() {
        // Two at 1.0 and three at 2.0: five hits are tied with something.
        assert_eq!(tied_hits(&[1.0, 1.0, 2.0, 2.0, 2.0, 3.0]), 5);
        assert_eq!(tied_hits(&[1.0, 2.0, 3.0]), 0);
        assert_eq!(tied_hits(&[]), 0);
    }

    fn hits_with(scores: Vec<f64>, total: u64) -> Hits {
        Hits {
            ids: (0..scores.len()).map(|i| format!("d{i}")).collect(),
            scores,
            sources: Vec::new(),
            total,
            aggs: Value::Null,
            elapsed_ms: 0.0,
            engine_took_ms: 0.0,
        }
    }

    #[test]
    fn a_page_ending_in_a_tie_is_detected_only_when_there_is_more_to_come() {
        // Page full, more matches exist, last score shared: arbitrary subset.
        assert!(cut_off_in_a_tie(&hits_with(vec![3.0, 1.0, 1.0], 99)));
        // Same page, but it is the whole result: nothing was cut off.
        assert!(!cut_off_in_a_tie(&hits_with(vec![3.0, 1.0, 1.0], 3)));
        // More to come, but the last score is unique.
        assert!(!cut_off_in_a_tie(&hits_with(vec![3.0, 2.0, 1.0], 99)));
        assert!(!cut_off_in_a_tie(&hits_with(vec![], 0)));
    }

    #[test]
    fn group_keys_read_the_collapse_field_out_of_each_source() {
        let mut h = hits_with(vec![1.0, 1.0], 2);
        h.sources = vec![json!({"author_id": "a1"}), json!({"id": "d9"})];
        assert_eq!(
            group_keys(&h, "author_id"),
            vec!["a1".to_string(), "<missing>".to_string()]
        );
    }

    #[test]
    fn terms_buckets_are_read_in_arrival_order() {
        let v = json!({"buckets": [{"key": "en", "doc_count": 9}, {"key": "te", "doc_count": 4}]});
        assert_eq!(
            terms_buckets(&v),
            vec![("en".to_string(), 9), ("te".to_string(), 4)]
        );
    }

    #[test]
    fn range_buckets_ignore_the_key_string_formatting() {
        let wagon = json!({"buckets": [
            {"key": "*-20", "from": null, "to": 20.0, "doc_count": 3},
            {"key": "20-35", "from": 20.0, "to": 35.0, "doc_count": 5}]});
        let os = json!({"buckets": [
            {"key": "*-20.0", "to": 20.0, "doc_count": 3},
            {"key": "20.0-35.0", "from": 20.0, "to": 35.0, "doc_count": 5}]});
        assert_eq!(range_buckets(&wagon), range_buckets(&os));
    }

    #[test]
    fn float_equality_is_relative() {
        assert!(num_eq(Some(1.0), Some(1.0 + 1e-13)));
        assert!(num_eq(Some(1e9), Some(1e9 + 1.0)));
        assert!(!num_eq(Some(1.0), Some(1.01)));
        assert!(!num_eq(Some(1.0), None));
        assert!(num_eq(None, None));
    }

    #[test]
    fn a_stats_mismatch_is_reported_field_by_field() {
        let specs = vec![("s".to_string(), AggShape::Stats)];
        let wagon = json!({"s": {"count": 3, "min": 1.0, "max": 3.0, "sum": 6.0, "avg": 2.0}});
        let os = json!({"s": {"count": 3, "min": 1.0, "max": 4.0, "sum": 6.0, "avg": 2.0}});
        let mut diffs = Vec::new();
        compare_aggs(&specs, &wagon, &os, "", &mut diffs);
        assert_eq!(diffs.len(), 1);
        assert!(diffs[0].contains("s.max"), "{diffs:?}");
    }

    #[test]
    fn nested_filter_aggs_are_walked() {
        let specs = vec![(
            "f".to_string(),
            AggShape::Filter(Box::new(vec![("t".to_string(), AggShape::Terms)])),
        )];
        let wagon =
            json!({"f": {"doc_count": 2, "t": {"buckets": [{"key": "a", "doc_count": 2}]}}});
        let os = json!({"f": {"doc_count": 2, "t": {"buckets": [{"key": "b", "doc_count": 2}]}}});
        let mut diffs = Vec::new();
        compare_aggs(&specs, &wagon, &os, "", &mut diffs);
        assert_eq!(diffs.len(), 1);
        assert!(diffs[0].starts_with("f.t:"), "{diffs:?}");
    }

    #[test]
    fn an_identical_aggregation_produces_no_differences() {
        let specs = vec![("v".to_string(), AggShape::SingleValue)];
        let same = json!({"v": {"value": 512}});
        let mut diffs = Vec::new();
        compare_aggs(&specs, &same, &same, "", &mut diffs);
        assert!(diffs.is_empty());
    }
}
