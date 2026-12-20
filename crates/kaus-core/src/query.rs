//! The query AST. `kaus-api` parses JSON into this; `kaus-query` compiles it into
//! Tantivy queries. Nothing else should pattern-match on it.

use crate::value::Value;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Query {
    MatchAll,
    MatchNone,
    /// Exact value on a keyword, numeric, bool or date field.
    Term {
        field: String,
        value: Value,
        /// Match the field's folded form, so `"MixedCase"` and `"mixedcase"`
        /// find the same documents.
        ///
        /// Needs a keyword field declared `"lowercase": true`, which is what
        /// writes the folded subfield; on a `text` field the analyzer has
        /// already folded the terms, so the main field is the folded view.
        /// Asking for it on a keyword field without one is refused by name
        /// rather than quietly answered case-sensitively.
        ///
        /// `prefix`, `regexp` and `wildcard` have taken this since they were
        /// written, and `term` dropped it on the floor: an unread key, so the
        /// request was accepted and answered with the case-sensitive match,
        /// which for a lowercased needle is reliably zero hits.
        #[serde(default)]
        case_insensitive: bool,
    },
    /// Nearest neighbours of `vector` on a `dense_vector` field.
    ///
    /// This is a query clause rather than a block beside the query, so that
    /// it composes: a `bool` can narrow what it ranks, and a `script_score`
    /// can wrap it and read its similarity through `score()` -- which is how
    /// a vector score meets a live counter in one expression. See
    /// `docs/adr/0004-vector-search.md`.
    Knn {
        field: String,
        vector: Vec<f32>,
        /// How many neighbours to keep. The clause matches at most this many
        /// documents, so a `bool` that filters *after* it can return fewer.
        k: usize,
        /// How hard to look, when the segment has a graph: the width of the
        /// candidate list an HNSW search carries. Higher is better recall and
        /// more work, and it is the only knob the graph has.
        ///
        /// `None` takes the default. It has no effect on a segment answered
        /// by the exhaustive scan, because an exact answer has nothing to
        /// trade -- which is also why this is an `Option` and not a number
        /// with a meaning on both paths.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        num_candidates: Option<usize>,
    },
    /// Any of the values. An empty list matches nothing.
    Terms {
        field: String,
        values: Vec<Value>,
    },
    Range {
        field: String,
        #[serde(default)]
        gte: Option<Value>,
        #[serde(default)]
        gt: Option<Value>,
        #[serde(default)]
        lte: Option<Value>,
        #[serde(default)]
        lt: Option<Value>,
    },
    Exists {
        field: String,
    },
    /// Analysed full-text. `operator` is "or" (default) or "and".
    Match {
        field: String,
        text: String,
        #[serde(default)]
        operator: Option<String>,
        #[serde(default)]
        fuzziness: Option<Fuzziness>,
        #[serde(default)]
        boost: Option<f32>,
    },
    /// Across several fields. `tie_breaker` selects dis-max behaviour.
    MultiMatch {
        fields: Vec<FieldBoost>,
        text: String,
        #[serde(default)]
        operator: Option<String>,
        #[serde(default)]
        fuzziness: Option<Fuzziness>,
        #[serde(default)]
        tie_breaker: Option<f32>,
    },
    Phrase {
        field: String,
        text: String,
        #[serde(default)]
        slop: u32,
        #[serde(default)]
        boost: Option<f32>,
    },
    /// Every token must match; the final token matches as a prefix. This is the
    /// search-as-you-type shape.
    PhrasePrefix {
        field: String,
        text: String,
        #[serde(default)]
        boost: Option<f32>,
    },
    /// Every token must match, and the last one matches as a prefix -- but in any
    /// order, unlike [`Query::PhrasePrefix`], which requires them adjacent.
    ///
    /// This is what a search-as-you-type box wants while someone is still typing:
    /// the words they have finished are terms, the word under the cursor is a
    /// prefix, and they may have typed them in any order.
    MatchBoolPrefix {
        field: String,
        text: String,
        #[serde(default)]
        operator: Option<String>,
        #[serde(default)]
        fuzziness: Option<Fuzziness>,
        #[serde(default)]
        minimum_should_match: Option<i32>,
        #[serde(default)]
        boost: Option<f32>,
    },
    /// Score by the best-matching clause rather than the sum of all of them.
    ///
    /// A document that matches one clause very well should not be beaten by one
    /// that matches several clauses poorly -- which is what [`Query::Bool`]'s
    /// `should` does, because it adds. `tie_breaker` adds back that fraction of
    /// the other clauses, so near-ties can still be separated.
    DisMax {
        queries: Vec<Query>,
        #[serde(default)]
        tie_breaker: Option<f32>,
        #[serde(default)]
        boost: Option<f32>,
    },
    Prefix {
        field: String,
        value: String,
        #[serde(default)]
        case_insensitive: bool,
    },
    Fuzzy {
        field: String,
        value: String,
        #[serde(default)]
        fuzziness: Option<Fuzziness>,
        #[serde(default)]
        transpositions: Option<bool>,
    },
    Regexp {
        field: String,
        pattern: String,
        #[serde(default)]
        case_insensitive: bool,
    },
    Wildcard {
        field: String,
        pattern: String,
        #[serde(default)]
        case_insensitive: bool,
    },
    Bool {
        #[serde(default)]
        must: Vec<Query>,
        #[serde(default)]
        should: Vec<Query>,
        /// Contributes no score. Prefer this to `must` for pure filtering.
        #[serde(default)]
        filter: Vec<Query>,
        #[serde(default)]
        must_not: Vec<Query>,
        #[serde(default)]
        minimum_should_match: Option<i32>,
    },
    /// Wrap a query so it contributes a constant score.
    ConstScore {
        query: Box<Query>,
        #[serde(default)]
        boost: Option<f32>,
    },
    Boost {
        query: Box<Query>,
        boost: f32,
    },
    /// Replace or combine the inner query's score with a compiled expression.
    /// The expression sees fast fields, counters, params and `now()`.
    ScriptScore {
        query: Box<Query>,
        /// Source of a `kaus-expr` expression.
        expr: String,
        #[serde(default)]
        mode: ScoreMode,
        #[serde(default)]
        min_score: Option<f32>,
    },
    /// Keep only documents for which the expression is truthy. Evaluated over
    /// fast fields and counters, so it needs no stored-field fetch.
    ScriptFilter {
        query: Box<Query>,
        expr: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreMode {
    /// Expression result becomes the score.
    #[default]
    Replace,
    Multiply,
    Sum,
    Min,
    Max,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldBoost {
    pub field: String,
    #[serde(default = "one")]
    pub boost: f32,
}
fn one() -> f32 {
    1.0
}

/// Edit distance. `Auto` tiers by term length, which is what users of other
/// engines will expect: 0 edits below `low`, 1 below `high`, 2 at or above.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Fuzziness {
    Exact(u8),
    Auto { low: usize, high: usize },
}

impl Default for Fuzziness {
    fn default() -> Self {
        Fuzziness::Auto { low: 5, high: 10 }
    }
}

impl Fuzziness {
    /// Edit distance for a term of this length. Capped at 2, matching Tantivy's
    /// automaton limit.
    pub fn distance_for(&self, term_len: usize) -> u8 {
        match self {
            Fuzziness::Exact(d) => (*d).min(2),
            Fuzziness::Auto { low, high } => {
                if term_len < *low {
                    0
                } else if term_len < *high {
                    1
                } else {
                    2
                }
            }
        }
    }
}

impl Query {
    /// The text this query looks for in `field`, for highlighting.
    ///
    /// Highlighting marks what the user searched for, so this gathers the
    /// *text-bearing* clauses -- the ones a person typed -- and nothing else.
    /// Three kinds are deliberately left out:
    ///
    /// - `filter` and `must_not` clauses of a [`Query::Bool`]. A filter
    ///   narrows the set; it is not what the user is looking at. Elasticsearch
    ///   highlights `must_not` terms in some configurations, which marks text
    ///   as matching because it was excluded, and that reads as a bug.
    /// - Patterns: `Regexp` and `Wildcard`. The pattern is not a term and
    ///   expanding it here would mean running the automaton twice.
    /// - Non-text clauses: `Range`, `Exists`, `Term` on a non-string value.
    ///
    /// The result is raw text, not tokens. The caller analyses it with the
    /// field's own analyser, so that highlighting agrees with matching.
    pub fn highlight_text(&self, field: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_highlight_text(field, &mut out);
        out
    }

    fn collect_highlight_text(&self, field: &str, out: &mut Vec<String>) {
        let mut push = |f: &str, t: &str| {
            if f == field && !t.is_empty() {
                out.push(t.to_string());
            }
        };
        match self {
            Query::Match { field: f, text, .. }
            | Query::Phrase { field: f, text, .. }
            | Query::PhrasePrefix { field: f, text, .. }
            | Query::MatchBoolPrefix { field: f, text, .. } => push(f, text),
            Query::Prefix {
                field: f, value, ..
            }
            | Query::Fuzzy {
                field: f, value, ..
            } => push(f, value),
            Query::Term { field: f, value, .. } => {
                if let Some(s) = value.as_str() {
                    push(f, s);
                }
            }
            Query::Terms { field: f, values } => {
                for v in values {
                    if let Some(s) = v.as_str() {
                        push(f, s);
                    }
                }
            }
            Query::MultiMatch { fields, text, .. } => {
                if fields.iter().any(|fb| fb.field == field) {
                    out.push(text.clone());
                }
            }
            // Only the scoring clauses: see the doc comment.
            Query::Bool { must, should, .. } => {
                for q in must.iter().chain(should) {
                    q.collect_highlight_text(field, out);
                }
            }
            Query::DisMax { queries, .. } => {
                for q in queries {
                    q.collect_highlight_text(field, out);
                }
            }
            Query::ConstScore { query, .. }
            | Query::Boost { query, .. }
            | Query::ScriptScore { query, .. }
            | Query::ScriptFilter { query, .. } => query.collect_highlight_text(field, out),
            Query::MatchAll
            | Query::MatchNone
            | Query::Range { .. }
            | Query::Exists { .. }
            | Query::Regexp { .. }
            // A neighbour is near in a space nobody reads; there are no words
            // in it to mark.
            | Query::Knn { .. }
            | Query::Wildcard { .. } => {}
        }
    }
}

#[cfg(test)]
mod highlight_text_tests {
    use super::*;

    fn m(field: &str, text: &str) -> Query {
        Query::Match {
            field: field.to_string(),
            text: text.to_string(),
            operator: None,
            fuzziness: None,
            boost: None,
        }
    }

    #[test]
    fn a_match_on_the_field_contributes_its_text() {
        assert_eq!(
            m("title", "red shoes").highlight_text("title"),
            ["red shoes"]
        );
    }

    #[test]
    fn a_match_on_another_field_does_not() {
        assert!(m("body", "red shoes").highlight_text("title").is_empty());
    }

    #[test]
    fn must_and_should_contribute_but_filter_and_must_not_do_not() {
        let q = Query::Bool {
            must: vec![m("title", "red")],
            should: vec![m("title", "bright")],
            filter: vec![m("title", "filtered")],
            must_not: vec![m("title", "excluded")],
            minimum_should_match: None,
        };
        let got = q.highlight_text("title");
        assert_eq!(
            got,
            ["red", "bright"],
            "a filter is not what the user is looking at"
        );
    }

    #[test]
    fn a_script_score_does_not_hide_the_query_underneath_it() {
        let q = Query::ScriptScore {
            query: Box::new(m("title", "red")),
            expr: "views".to_string(),
            mode: ScoreMode::Replace,
            min_score: None,
        };
        assert_eq!(q.highlight_text("title"), ["red"]);
    }

    #[test]
    fn patterns_contribute_nothing_because_a_pattern_is_not_a_term() {
        let q = Query::Wildcard {
            field: "title".to_string(),
            pattern: "re*".to_string(),
            case_insensitive: false,
        };
        assert!(q.highlight_text("title").is_empty());
    }

    #[test]
    fn a_multi_match_counts_when_it_names_the_field() {
        let q = Query::MultiMatch {
            fields: vec![
                FieldBoost {
                    field: "title".into(),
                    boost: 1.0,
                },
                FieldBoost {
                    field: "body".into(),
                    boost: 1.0,
                },
            ],
            text: "red shoes".to_string(),
            operator: None,
            fuzziness: None,
            tie_breaker: None,
        };
        assert_eq!(q.highlight_text("body"), ["red shoes"]);
        assert!(q.highlight_text("other").is_empty());
    }
}
