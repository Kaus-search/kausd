//! Pass/fail thresholds, so the harness can become a CI gate without anyone
//! editing Rust to change what "acceptable" means.
//!
//! Defaults live here; a JSON file passed with `--thresholds` overrides any
//! subset of them. Every field is deliberately explicit — a gate whose rules
//! are implicit in the code is a gate nobody trusts.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thresholds {
    /// Filter-only queries carry no scores, so the two engines must return the
    /// same documents and the same total. A difference here is a bug.
    pub filter_only_must_match_exactly: bool,
    /// A query whose sort is fully specified has exactly one correct answer.
    pub ordered_results_must_match_exactly: bool,
    /// Aggregations are counts and sums; they must agree.
    pub aggregations_must_match: bool,

    /// Rank agreement floors for scored queries. BM25 scores differ by design
    /// (global vs per-shard IDF), so these are about order, not scores.
    pub min_overlap_at_10: f64,
    pub min_overlap_at_50: f64,
    pub min_ndcg_at_10: f64,
    pub min_kendall_tau: f64,

    /// Fail when Wagon's p95 is worse than OpenSearch's by more than this
    /// factor on any case. `0` disables the latency gate — which is the
    /// default, because latency on a shared laptop is too noisy to gate on and
    /// pretending otherwise would be dishonest.
    pub max_wagon_p95_ratio: f64,

    /// Cases excluded from the gate by name. A waived case is still measured
    /// and still printed with its differences; it just does not fail the run.
    /// Use it only for differences that are understood and written down.
    pub waive: Vec<String>,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            filter_only_must_match_exactly: true,
            ordered_results_must_match_exactly: true,
            aggregations_must_match: true,
            min_overlap_at_10: 0.8,
            min_overlap_at_50: 0.8,
            min_ndcg_at_10: 0.8,
            min_kendall_tau: 0.5,
            max_wagon_p95_ratio: 0.0,
            // The two AUTO-fuzziness cases compare, on purpose, two queries
            // that are not the same query: each engine's own AUTO tiering.
            // They exist to measure that divergence, not to gate on it.
            // The sloppy-phrase cases diverge in ways that are understood,
            // written down in the case notes, and reported in full. Waiving
            // them keeps the gate usable; it does not hide them.
            waive: vec![
                "fuzzy_auto_tiers_en".into(),
                "fuzzy_auto_tiers_te".into(),
                "phrase_slop_en".into(),
                "phrase_slop_repeated_term_en".into(),
                "phrase_slop_repeated_term_te".into(),
                "phrase_slop_te".into(),
            ],
        }
    }
}

impl Thresholds {
    pub fn load(path: &Path) -> Result<Thresholds> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading thresholds from {}", path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("parsing thresholds from {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_gate_correctness_and_not_latency() {
        let t = Thresholds::default();
        assert!(t.filter_only_must_match_exactly);
        assert!(t.ordered_results_must_match_exactly);
        assert!(t.aggregations_must_match);
        assert_eq!(t.max_wagon_p95_ratio, 0.0);
    }

    #[test]
    fn a_partial_file_overrides_only_what_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        std::fs::write(&path, r#"{"min_overlap_at_10": 0.95, "waive": []}"#).unwrap();
        let t = Thresholds::load(&path).unwrap();
        assert_eq!(t.min_overlap_at_10, 0.95);
        assert_eq!(t.min_overlap_at_50, 0.8);
        assert!(t.waive.is_empty());
        assert!(t.aggregations_must_match);
    }

    #[test]
    fn an_unknown_key_is_an_error_rather_than_a_silent_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        std::fs::write(&path, r#"{"min_overlap_at_11": 0.95}"#).unwrap();
        assert!(Thresholds::load(&path).is_err());
    }

    #[test]
    fn thresholds_round_trip_through_json() {
        let t = Thresholds::default();
        let text = serde_json::to_string(&t).unwrap();
        let back: Thresholds = serde_json::from_str(&text).unwrap();
        assert_eq!(back.min_kendall_tau, t.min_kendall_tau);
        assert_eq!(back.waive, t.waive);
    }
}
