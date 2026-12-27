//! The collection statistics a search needs to score the same everywhere.
//!
//! BM25 scores a document using how rare a term is: `idf` falls as more
//! documents contain it. A shard that holds a tenth of the index sees a
//! tenth of the occurrences, so it computes a different `idf`, and the
//! scores it returns are not comparable with another shard's. Merge them by
//! score and the order is wrong -- not subtly, either: a term that is common
//! overall but rare on one shard will drag that shard's documents to the top
//! of every result page.
//!
//! Elasticsearch's default accepts this. `query_then_fetch` asks each shard
//! for its own answer and merges, and the documentation describes the result
//! as usually close enough, which it usually is, and sometimes is not. The
//! shape of the error depends on how documents happened to land on shards,
//! which is why it is so hard to notice: the same query against the same
//! data returns a different order after a reindex.
//!
//! Wagon collects the statistics first. One round trip asks every node for
//! the document frequencies of the query's terms, those are summed, and the
//! second round trip hands every node the same totals to score against. Two
//! round trips instead of one -- that is what correctness costs here, and
//! `search_type=query_then_fetch` is how to decline to pay it.
//!
//! Not every term can be collected this way. A `fuzzy`, `regexp`, `prefix`
//! or `wildcard` query does not know its terms until it walks each segment's
//! dictionary, so there is nothing to ask for in the first round trip. Those
//! terms fall back to the node's own statistics, which is what Elasticsearch
//! does for every term. See `ServedStats` in the engine.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Summed collection statistics from one or more nodes.
///
/// Terms are keyed by their serialized form, base64 so that it survives
/// JSON. The bytes are tantivy's and are not inspected here: this type only
/// adds numbers up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterStats {
    /// Documents across every shard counted.
    #[serde(default)]
    pub total_docs: u64,
    /// Tokens per field, by tantivy field id. BM25 needs this for the
    /// average field length.
    #[serde(default)]
    pub field_tokens: BTreeMap<u32, u64>,
    /// How many documents hold each term.
    #[serde(default)]
    pub doc_freq: BTreeMap<String, u64>,
}

impl ClusterStats {
    /// Add another node's numbers to these.
    ///
    /// Saturating rather than wrapping: a document count that wrapped to
    /// near zero would make every term look vanishingly rare and invert the
    /// ranking, which is a far worse failure than a count pinned at the
    /// largest number a u64 can hold.
    pub fn merge(&mut self, other: &ClusterStats) {
        self.total_docs = self.total_docs.saturating_add(other.total_docs);
        for (field, tokens) in &other.field_tokens {
            let slot = self.field_tokens.entry(*field).or_insert(0);
            *slot = slot.saturating_add(*tokens);
        }
        for (term, freq) in &other.doc_freq {
            let slot = self.doc_freq.entry(term.clone()).or_insert(0);
            *slot = slot.saturating_add(*freq);
        }
    }

    /// Whether anything was collected. An empty set means every term falls
    /// back to local statistics, which is the behaviour to avoid silently.
    pub fn is_empty(&self) -> bool {
        self.total_docs == 0 && self.doc_freq.is_empty() && self.field_tokens.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(docs: u64, terms: &[(&str, u64)]) -> ClusterStats {
        ClusterStats {
            total_docs: docs,
            field_tokens: BTreeMap::from([(0, docs * 10)]),
            doc_freq: terms.iter().map(|(t, f)| ((*t).to_string(), *f)).collect(),
        }
    }

    #[test]
    fn merging_sums_every_part() {
        let mut a = stats(100, &[("x", 5), ("y", 2)]);
        a.merge(&stats(50, &[("y", 3), ("z", 7)]));
        assert_eq!(a.total_docs, 150);
        assert_eq!(a.field_tokens[&0], 1500);
        assert_eq!(a.doc_freq["x"], 5);
        assert_eq!(a.doc_freq["y"], 5, "a term on both nodes must be summed");
        assert_eq!(a.doc_freq["z"], 7);
    }

    #[test]
    fn merging_is_order_independent() {
        let (x, y, z) = (
            stats(10, &[("a", 1)]),
            stats(20, &[("a", 2), ("b", 1)]),
            stats(30, &[("b", 5)]),
        );
        let mut forwards = x.clone();
        forwards.merge(&y);
        forwards.merge(&z);
        let mut backwards = z.clone();
        backwards.merge(&y);
        backwards.merge(&x);
        assert_eq!(
            forwards, backwards,
            "the same cluster must produce the same statistics whatever order \
             the nodes answer in, or the same query scores differently run to run"
        );
    }

    #[test]
    fn merging_nothing_changes_nothing() {
        let before = stats(10, &[("a", 1)]);
        let mut after = before.clone();
        after.merge(&ClusterStats::default());
        assert_eq!(before, after);
    }

    #[test]
    fn an_absurd_count_saturates_rather_than_wrapping() {
        let mut a = ClusterStats {
            total_docs: u64::MAX - 1,
            field_tokens: BTreeMap::from([(0, u64::MAX)]),
            doc_freq: BTreeMap::from([("a".into(), u64::MAX)]),
        };
        a.merge(&stats(1000, &[("a", 1000)]));
        assert_eq!(a.total_docs, u64::MAX);
        assert_eq!(a.field_tokens[&0], u64::MAX);
        assert_eq!(a.doc_freq["a"], u64::MAX);
    }

    #[test]
    fn it_survives_the_wire() {
        let a = stats(42, &[("dGVybQ", 7)]);
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<ClusterStats>(&json).unwrap(), a);
    }

    #[test]
    fn empty_is_recognised_as_empty() {
        assert!(ClusterStats::default().is_empty());
        assert!(!stats(1, &[]).is_empty());
    }
}
