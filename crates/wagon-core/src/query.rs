//! The query AST. `wagon-api` parses JSON into this; `wagon-query` compiles it into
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
        /// How many of the words have to match, when `operator` leaves them
        /// optional.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum_should_match: Option<MinimumShouldMatch>,
        #[serde(default, skip_serializing_if = "TextOptions::is_default")]
        options: TextOptions,
    },
    /// Across several fields. `tie_breaker` selects dis-max behaviour.
    MultiMatch {
        fields: Vec<FieldBoost>,
        text: String,
        /// What is asked of each field, and how the fields are put together.
        #[serde(default, skip_serializing_if = "MultiMatchKind::is_default")]
        kind: MultiMatchKind,
        /// For the phrase kinds: how far the words may be moved.
        #[serde(default, skip_serializing_if = "is_zero")]
        slop: u32,
        #[serde(default)]
        operator: Option<String>,
        #[serde(default)]
        fuzziness: Option<Fuzziness>,
        #[serde(default)]
        tie_breaker: Option<f32>,
        /// How many of the words have to match, when `operator` leaves them
        /// optional.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum_should_match: Option<MinimumShouldMatch>,
        #[serde(default, skip_serializing_if = "TextOptions::is_default")]
        options: TextOptions,
    },
    Phrase {
        field: String,
        text: String,
        #[serde(default)]
        slop: u32,
        #[serde(default)]
        boost: Option<f32>,
        #[serde(default, skip_serializing_if = "TextOptions::is_default")]
        options: TextOptions,
    },
    /// Every token must match; the final token matches as a prefix. This is the
    /// search-as-you-type shape.
    PhrasePrefix {
        field: String,
        text: String,
        #[serde(default)]
        boost: Option<f32>,
        #[serde(default, skip_serializing_if = "TextOptions::is_default")]
        options: TextOptions,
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
        minimum_should_match: Option<MinimumShouldMatch>,
        #[serde(default)]
        boost: Option<f32>,
        #[serde(default, skip_serializing_if = "TextOptions::is_default")]
        options: TextOptions,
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
        /// How many leading characters have to be exactly right.
        #[serde(default, skip_serializing_if = "is_zero")]
        prefix_length: u32,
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
        /// Source of a `wagon-expr` expression.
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

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Settings every analysed clause takes, and few requests need.
///
/// ```json
/// {"type": "match", "field": "sku", "text": "AB 12",
///  "options": {"analyzer": "keyword"}}
/// ```
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TextOptions {
    /// Analyse the query's text with this analyzer and not the field's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analyzer: Option<String>,
    /// What a text that analyses to nothing matches: `"none"` or `"all"`.
    /// A query of nothing but stop words is the usual way to get there.
    pub zero_terms_query: ZeroTerms,
    /// With `fuzziness`: how many leading characters have to be exactly right.
    pub prefix_length: u32,
    /// With `fuzziness`: whether two swapped neighbours are one edit (the
    /// default) or two.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transpositions: Option<bool>,
}

impl TextOptions {
    pub fn is_default(&self) -> bool {
        *self == TextOptions::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZeroTerms {
    #[default]
    None,
    All,
}

/// What a [`Query::MultiMatch`] asks of its fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultiMatchKind {
    /// A `match` on each field.
    #[default]
    Match,
    /// The words in order and together, all in one field.
    Phrase,
    /// The same, with the last word a prefix.
    PhrasePrefix,
    /// The words in any order in one field, with the last one a prefix.
    BoolPrefix,
    /// The fields read as one: `operator` and `minimum_should_match` count
    /// words found in *any* of them, so a first name in one field and a last
    /// name in another satisfy `"and"`.
    CrossFields,
}

impl MultiMatchKind {
    pub fn is_default(&self) -> bool {
        *self == MultiMatchKind::Match
    }
}

/// `minimum_should_match`, in every spelling Elasticsearch has.
///
/// `2`, `-1` (all but one), `"75%"`, `"-25%"` (all but a quarter), and
/// `"2<75%"`: all of them up to two clauses, three quarters beyond that.
/// Several of those last ones may follow each other, in increasing order.
///
/// It is kept as written until the clauses have been counted, because for a
/// `match` they are the words the analyzer produces.
#[derive(Debug, Clone, PartialEq)]
pub enum MinimumShouldMatch {
    Count(i64),
    Percent(i64),
    Above(Vec<(i64, MinimumShouldMatch)>),
}

impl MinimumShouldMatch {
    /// How many of `clauses` have to match.
    ///
    /// Never negative, and it may be more than there are: that matches
    /// nothing, which is what the engines this syntax comes from do.
    pub fn resolve(&self, clauses: usize) -> usize {
        let total = clauses as i64;
        let required = match self {
            MinimumShouldMatch::Count(n) if *n < 0 => total.saturating_add(*n),
            MinimumShouldMatch::Count(n) => *n,
            MinimumShouldMatch::Percent(p) => {
                // Towards zero on both sides: 75% of three is two, and "all
                // but 25%" of three lets none be missing.
                let share = total.saturating_mul(*p) / 100;
                if *p < 0 {
                    total + share
                } else {
                    share
                }
            }
            MinimumShouldMatch::Above(steps) => {
                return steps
                    .iter()
                    .take_while(|(above, _)| total > *above)
                    .last()
                    .map_or(clauses, |(_, then)| then.resolve(clauses))
            }
        };
        required.max(0) as usize
    }
}

impl std::str::FromStr for MinimumShouldMatch {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let bad = || {
            format!(
                "minimum_should_match {s:?} is not a number, a percentage such as \"75%\", \
                 or a condition such as \"2<75%\""
            )
        };
        let simple = |t: &str| -> Option<MinimumShouldMatch> {
            match t.strip_suffix('%') {
                Some(p) => p.trim().parse().ok().map(MinimumShouldMatch::Percent),
                None => t.parse().ok().map(MinimumShouldMatch::Count),
            }
        };
        let t = s.trim();
        if !t.contains('<') {
            return simple(t).ok_or_else(bad);
        }
        // `3 < 90%` is legal, so the spaces around a `<` separate nothing.
        let joined = t.split('<').map(str::trim).collect::<Vec<_>>().join("<");
        let mut steps: Vec<(i64, MinimumShouldMatch)> = Vec::new();
        for step in joined.split_whitespace() {
            let (above, then) = step.split_once('<').ok_or_else(bad)?;
            let above: i64 = above.parse().map_err(|_| bad())?;
            if steps.last().is_some_and(|(before, _)| *before >= above) {
                return Err(format!(
                    "minimum_should_match {s:?} has its conditions out of order: each has to be \
                     for more clauses than the one before"
                ));
            }
            steps.push((above, simple(then).ok_or_else(bad)?));
        }
        Ok(MinimumShouldMatch::Above(steps))
    }
}

impl std::fmt::Display for MinimumShouldMatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MinimumShouldMatch::Count(n) => write!(f, "{n}"),
            MinimumShouldMatch::Percent(p) => write!(f, "{p}%"),
            MinimumShouldMatch::Above(steps) => {
                for (i, (above, then)) in steps.iter().enumerate() {
                    write!(f, "{}{above}<{then}", if i > 0 { " " } else { "" })?;
                }
                Ok(())
            }
        }
    }
}

impl Serialize for MinimumShouldMatch {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            MinimumShouldMatch::Count(n) => s.serialize_i64(*n),
            other => s.collect_str(other),
        }
    }
}

impl<'de> Deserialize<'de> for MinimumShouldMatch {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "minimum_should_match takes a whole number or a string"
        )]
        enum Raw {
            Count(i64),
            Spec(String),
        }
        match Raw::deserialize(d)? {
            Raw::Count(n) => Ok(MinimumShouldMatch::Count(n)),
            Raw::Spec(s) => s.parse().map_err(serde::de::Error::custom),
        }
    }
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

/// One field of a `multi_match`, and its weight.
///
/// Two spellings, because Elasticsearch has one and Wagon had the other:
///
/// ```json
/// {"fields": ["title", "body^2", {"field": "tags", "boost": 0.5}]}
/// ```
///
/// A bare string is the field at boost 1.0, `name^n` is the field at boost
/// `n`, and the object form is what Wagon accepted before. They mix freely in
/// one array. The string forms exist because every request migrated from
/// Elasticsearch is written that way, and refusing them -- which is what
/// `invalid type: string "title", expected struct FieldBoost` did -- made the
/// first thing anyone pasted fail for a reason that reads like a bug in the
/// server rather than a difference in spelling.
///
/// **A field name containing a caret is unreachable through the string form.**
/// The split is at the *last* caret and the suffix must parse as a finite
/// `f32`, so `"a^b"` is an error naming the field rather than a silent boost
/// of 1.0 -- `"title^tow"` for `"title^two"` would otherwise score nothing
/// like what was asked for and say nothing. The object form imposes no such
/// rule and reaches every possible name, which is what the error points at.
///
/// Serialising always produces the object form, for the same reason: it is
/// the only one of the three that can round-trip every field name. A field
/// genuinely named `a^2` written back out as the string `"a^2"` would read
/// back as field `a` boosted by 2.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldBoost {
    pub field: String,
    #[serde(default = "one")]
    pub boost: f32,
}
fn one() -> f32 {
    1.0
}

/// `name`, or `name^boost`. The error is the message a caller sees.
///
/// Public because `wagon-es` parses the same syntax out of an Elasticsearch
/// body and used to do it with its own `parse().unwrap_or(1.0)`, so the two
/// layers disagreed about `"title^tow"`: a 400 here and a silent boost of
/// one there, for the same five characters.
impl std::str::FromStr for FieldBoost {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<FieldBoost, String> {
        let Some((name, boost)) = s.rsplit_once('^') else {
            return Ok(FieldBoost {
                field: s.to_string(),
                boost: 1.0,
            });
        };
        if name.is_empty() {
            return Err(format!(
                "`{s}`: a multi_match field needs a name before the `^`"
            ));
        }
        // `inf` and `NaN` parse as f32 and cannot be written in the object
        // form, because JSON has no literal for either. Rejecting them here
        // keeps the two spellings able to express exactly the same set of
        // boosts; a NaN boost would otherwise poison every score it touched.
        match boost.parse::<f32>() {
            Ok(b) if b.is_finite() => Ok(FieldBoost {
                field: name.to_string(),
                boost: b,
            }),
            _ => Err(format!(
                "`{s}`: `{boost}` is not a boost. A multi_match field is \
                 `name`, or `name^2.5` for a weight; a field whose name \
                 contains a `^` has to be written as \
                 {{\"field\": \"{s}\", \"boost\": 1.0}}"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for FieldBoost {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(FieldBoostVisitor)
    }
}

struct FieldBoostVisitor;

impl<'de> serde::de::Visitor<'de> for FieldBoostVisitor {
    type Value = FieldBoost;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(r#"a field name, "name^boost", or {"field": ..., "boost": ...}"#)
    }

    fn visit_str<E: serde::de::Error>(self, s: &str) -> std::result::Result<FieldBoost, E> {
        s.parse::<FieldBoost>().map_err(E::custom)
    }

    /// Written out rather than derived, because the derived one cannot be
    /// reached from a visitor -- and because it accepted any key it did not
    /// know, which is the hole `deny_unknown_fields` on `Query` closed one
    /// level up. `{"field": "t", "boostt": 3}` used to be a silent boost of 1.
    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<FieldBoost, A::Error> {
        use serde::de::Error;
        let mut field: Option<String> = None;
        let mut boost: Option<f32> = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "field" => {
                    if field.is_some() {
                        return Err(A::Error::duplicate_field("field"));
                    }
                    field = Some(map.next_value()?);
                }
                "boost" => {
                    if boost.is_some() {
                        return Err(A::Error::duplicate_field("boost"));
                    }
                    boost = Some(map.next_value()?);
                }
                other => return Err(A::Error::unknown_field(other, &["field", "boost"])),
            }
        }
        Ok(FieldBoost {
            field: field.ok_or_else(|| A::Error::missing_field("field"))?,
            boost: boost.unwrap_or_else(one),
        })
    }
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
    /// Whether a score decides if a document matches, somewhere in this query.
    ///
    /// Scoring is otherwise skipped when nothing sorts on it. Such a query
    /// needs it regardless, and needs it from the same statistics every other
    /// shard uses, or the documents on two shards are held to different bars.
    pub fn matches_by_score(&self) -> bool {
        match self {
            Query::ScriptScore {
                min_score: Some(_), ..
            } => true,
            Query::ScriptScore { query, .. }
            | Query::ScriptFilter { query, .. }
            | Query::ConstScore { query, .. }
            | Query::Boost { query, .. } => query.matches_by_score(),
            Query::Bool {
                must,
                should,
                filter,
                must_not,
                ..
            } => [must, should, filter, must_not]
                .into_iter()
                .flatten()
                .any(Query::matches_by_score),
            Query::DisMax { queries, .. } => queries.iter().any(Query::matches_by_score),
            _ => false,
        }
    }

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
            minimum_should_match: None,
            options: Default::default(),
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
            minimum_should_match: None,
            kind: Default::default(),
            slop: 0,
            options: Default::default(),
        };
        assert_eq!(q.highlight_text("body"), ["red shoes"]);
        assert!(q.highlight_text("other").is_empty());
    }
}

#[cfg(test)]
mod field_boost_tests {
    //! `multi_match.fields` in all three spellings.
    //!
    //! Only the object form existed, and the string forms are what every
    //! request migrated from Elasticsearch is written in, so the first body
    //! anyone pasted came back `invalid type: string "title", expected
    //! struct FieldBoost` -- which reads like the server is broken rather
    //! than like two engines spelling one thing differently.

    use super::*;

    fn fields(json: &str) -> Vec<FieldBoost> {
        let q: Query = serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"));
        match q {
            Query::MultiMatch { fields, .. } => fields,
            other => panic!("not a multi_match: {other:?}"),
        }
    }

    fn err(json: &str) -> String {
        serde_json::from_str::<Query>(json)
            .map(|q| panic!("accepted: {q:?}"))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn all_three_spellings_mix_in_one_array() {
        let got = fields(
            r#"{"type":"multi_match","text":"x",
                "fields":["title","body^2",{"field":"tags","boost":0.5},
                          {"field":"notes"}]}"#,
        );
        assert_eq!(
            got,
            vec![
                FieldBoost {
                    field: "title".into(),
                    boost: 1.0
                },
                FieldBoost {
                    field: "body".into(),
                    boost: 2.0
                },
                FieldBoost {
                    field: "tags".into(),
                    boost: 0.5
                },
                FieldBoost {
                    field: "notes".into(),
                    boost: 1.0
                },
            ]
        );
    }

    #[test]
    fn a_caret_suffix_that_is_not_a_number_is_refused_by_name() {
        // The reason the split is strict. `"title^tow"` is a typo for
        // `"title^two"`, and the alternative -- Elasticsearch's own, and the
        // one `wagon-es` used to use -- is to score it at boost 1.0 and say
        // nothing, which is this repository's most-repeated bug.
        let e = err(r#"{"type":"multi_match","text":"x","fields":["title^tow"]}"#);
        assert!(e.contains("title^tow"), "{e}");
        assert!(
            e.contains("field"),
            "the error must point at the object form: {e}"
        );

        // Not a number either: JSON cannot write these in the object form,
        // so accepting them from a string would make the two spellings
        // disagree about what a boost is.
        for bad in ["title^inf", "title^NaN", "title^", "^2"] {
            let json = format!(r#"{{"type":"multi_match","text":"x","fields":["{bad}"]}}"#);
            err(&json);
        }
    }

    #[test]
    fn a_field_name_with_a_caret_is_reachable_through_the_object_form() {
        // The documented escape hatch, and the reason serialising never
        // produces a string: `"a^2"` written out and read back would become
        // field `a` boosted by two.
        let got = fields(r#"{"type":"multi_match","text":"x","fields":[{"field":"a^2"}]}"#);
        assert_eq!(got[0].field, "a^2");
        assert_eq!(got[0].boost, 1.0);

        let round_tripped: FieldBoost =
            serde_json::from_str(&serde_json::to_string(&got[0]).expect("serialise"))
                .expect("deserialise");
        assert_eq!(round_tripped, got[0]);
    }

    #[test]
    fn the_string_form_round_trips_through_the_object_form() {
        let got = fields(r#"{"type":"multi_match","text":"x","fields":["body^2"]}"#);
        let text = serde_json::to_string(&got[0]).expect("serialise");
        assert_eq!(text, r#"{"field":"body","boost":2.0}"#);
        assert_eq!(
            serde_json::from_str::<FieldBoost>(&text).expect("deserialise"),
            got[0]
        );
    }

    #[test]
    fn a_key_the_object_form_does_not_read_is_an_error() {
        // `Query` carries `deny_unknown_fields`; the derived `FieldBoost`
        // did not, so a misspelt `boost` inside it was a silent boost of 1.
        let e = err(r#"{"type":"multi_match","text":"x","fields":[{"field":"t","boostt":3}]}"#);
        assert!(e.contains("boostt"), "{e}");
    }

    #[test]
    fn minimum_should_match_reads_every_spelling_and_writes_it_back() {
        // Worked out with Lucene's rule: truncate, and never below zero.
        for (spelling, of_four) in [
            ("2", 2),
            ("-1", 3),
            ("-9", 0),
            ("9", 9),
            (r#""75%""#, 3),
            (r#""70%""#, 2),
            (r#""-25%""#, 3),
            (r#""-20%""#, 4),
            (r#""3<50%""#, 2),
            (r#""4<50%""#, 4),
            (r#""2<-1 3<1 9<5""#, 1),
        ] {
            let m: MinimumShouldMatch = serde_json::from_str(spelling).expect(spelling);
            assert_eq!(m.resolve(4), of_four, "{spelling}");
            assert_eq!(serde_json::to_string(&m).unwrap(), spelling);
        }
        for bad in [
            r#""most""#,
            r#""7.5%""#,
            r#""2<""#,
            r#""3<1 2<1""#,
            "1.5",
            "true",
        ] {
            assert!(
                serde_json::from_str::<MinimumShouldMatch>(bad).is_err(),
                "{bad}"
            );
        }
    }
}
