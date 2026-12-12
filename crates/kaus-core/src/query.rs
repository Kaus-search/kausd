//! The query AST. `kaus-api` parses JSON into this; `kaus-query` compiles it into
//! Tantivy queries. Nothing else should pattern-match on it.

use crate::value::Value;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Query {
    MatchAll,
    MatchNone,
    /// Exact value on a keyword, numeric, bool or date field.
    Term {
        field: String,
        value: Value,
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
