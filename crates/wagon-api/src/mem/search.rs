//! The reference read path: matching, scoring, sorting, collapse and aggregations
//! over documents held in memory.
//!
//! This exists so the HTTP layer has something real to answer with while
//! `wagon-query` (query compilation), `wagon-collect` (collectors, aggregations,
//! cursors) and `wagon-expr` (ranking expressions) are built. Relevance here is a
//! deliberately simple token-overlap score, not BM25: swap
//! [`crate::mem::MemEngine::search`] onto `wagon_query::compile` plus a
//! `wagon_collect` collector and this module goes away.

use crate::engine::ExprEngine;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use unicode_segmentation::UnicodeSegmentation;
use wagon_core::query::{
    Fuzziness, MinimumShouldMatch, MultiMatchKind, Query, ScoreMode, TextOptions, ZeroTerms,
};
use wagon_core::search::{Aggregation, Hit, SortKey};
use wagon_core::store::{CounterView, EvalContext};
use wagon_core::{Document, Result, Value, WagonError};

/// Tokeniser stand-in for `wagon-analysis`: UAX #29 word boundaries, lowercased.
/// Keeps combining marks attached, so Indic scripts tokenise as words rather
/// than fragments.
pub fn tokenize(text: &str) -> Vec<(String, usize, usize)> {
    text.split_word_bound_indices()
        .filter(|(_, w)| w.chars().any(char::is_alphanumeric))
        .map(|(i, w)| (w.to_lowercase(), i, i + w.len()))
        .collect()
}

fn terms_of(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for item in v.iter_values() {
        match item {
            Value::Str(s) => out.extend(tokenize(s).into_iter().map(|(t, _, _)| t)),
            Value::Null => {}
            other => {
                if let Some(f) = other.as_f64() {
                    out.push(format!("{f}"));
                }
            }
        }
    }
    out
}

/// Each term of a field once, which is what a document frequency counts.
pub(super) fn distinct_terms(doc: &Document, field: &str, keyword: bool) -> BTreeSet<String> {
    let value = doc.get(field);
    let terms = if keyword {
        keyword_of(&value)
    } else {
        terms_of(&value)
    };
    terms.into_iter().collect()
}

fn keyword_of(v: &Value) -> Vec<String> {
    v.iter_values()
        .filter(|x| !x.is_null())
        .map(|x| match x {
            Value::Str(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            other => other
                .as_f64()
                .map(|f| {
                    if f.fract() == 0.0 {
                        format!("{}", f as i64)
                    } else {
                        format!("{f}")
                    }
                })
                .unwrap_or_default(),
        })
        .collect()
}

/// Total order over values, used for sorting and range bounds. Numbers compare
/// numerically, strings lexicographically, anything else is incomparable.
pub fn cmp_values(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, Value::Null) => Some(Ordering::Equal),
        (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x.partial_cmp(&y),
            _ => None,
        },
    }
}

fn value_eq(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => x == y,
        _ => matches!(cmp_values(a, b), Some(Ordering::Equal)),
    }
}

/// The words of a query, by the analyzer it names or as every field here is
/// split.
fn needles(text: &str, options: &TextOptions) -> Result<Vec<String>> {
    Ok(match &options.analyzer {
        Some(named) => wagon_analysis::analyze(named, text)?
            .into_iter()
            .map(|t| t.text)
            .collect(),
        None => tokenize(text).into_iter().map(|(t, _, _)| t).collect(),
    })
}

fn zero_terms(options: &TextOptions, boost: Option<f32>) -> Option<f32> {
    (options.zero_terms_query == ZeroTerms::All).then(|| boost.unwrap_or(1.0))
}

/// Whether enough of a query's words were found.
fn enough(
    operator: &Option<String>,
    minimum: &Option<MinimumShouldMatch>,
    hits: usize,
    words: usize,
) -> bool {
    let required = match minimum {
        _ if operator.as_deref() == Some("and") => words,
        // It does not apply to a single word: see `Words::combine` in
        // wagon-query.
        Some(m) if words > 1 => m.resolve(words).max(1),
        _ => 1,
    };
    hits >= required
}

fn has_word(
    haystack: &[String],
    word: &str,
    fuzziness: Option<&Fuzziness>,
    options: &TextOptions,
) -> bool {
    let distance = fuzziness.map_or(0, |f| f.distance_for(word.chars().count())) as usize;
    haystack.iter().any(|h| {
        let fixed = options.prefix_length as usize;
        h == word
            || (h.chars().take(fixed).eq(word.chars().take(fixed))
                && word.chars().nth(fixed).is_some()
                && levenshtein(h, word, options.transpositions.unwrap_or(true)) <= distance)
    })
}

/// Edits between two words, a swap of neighbours being one with
/// `transpositions` and two without.
fn levenshtein(a: &str, b: &str, transpositions: bool) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    rows[0] = (0..=b.len()).collect();
    for i in 1..=a.len() {
        rows[i][0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + cost);
            let swapped = i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1];
            if transpositions && swapped {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// `*` and `?` globbing, used for `Wildcard`.
fn glob(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => go(&p[1..], t) || (!t.is_empty() && go(p, &t[1..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some(c) => !t.is_empty() && t[0] == *c && go(&p[1..], &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

/// What one document looks like while it is being scored.
pub struct DocCtx<'a> {
    pub doc: &'a Document,
    pub counters: &'a dyn CounterView,
    pub counter_defaults: &'a BTreeMap<String, Value>,
    pub params: &'a BTreeMap<String, Value>,
    pub now_ms: i64,
    pub score: f64,
}

impl EvalContext for DocCtx<'_> {
    fn field(&self, name: &str) -> Value {
        self.doc.get(name)
    }
    fn counter(&self, name: &str) -> Value {
        let v = self.counters.get(&self.doc.id, name);
        if v.is_null() {
            self.counter_defaults
                .get(name)
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            v
        }
    }
    fn param(&self, name: &str) -> Value {
        self.params.get(name).cloned().unwrap_or(Value::Null)
    }
    fn score(&self) -> f64 {
        self.score
    }
    fn now_ms(&self) -> i64 {
        self.now_ms
    }
}

pub struct Matcher<'a> {
    pub counters: &'a dyn CounterView,
    pub counter_defaults: &'a BTreeMap<String, Value>,
    pub params: &'a BTreeMap<String, Value>,
    pub now_ms: i64,
    pub exprs: &'a dyn ExprEngine,
}

impl Matcher<'_> {
    fn ctx<'d>(&'d self, doc: &'d Document, score: f64) -> DocCtx<'d> {
        DocCtx {
            doc,
            counters: self.counters,
            counter_defaults: self.counter_defaults,
            params: self.params,
            now_ms: self.now_ms,
            score,
        }
    }

    /// `None` when the document does not match, otherwise its score.
    pub fn score(&self, doc: &Document, q: &Query) -> Result<Option<f32>> {
        Ok(match q {
            Query::MatchAll => Some(1.0),
            Query::MatchNone => None,
            // This engine scores one document at a time, with no view of the
            // others. `knn` keeps the best k, which is a statement about the
            // set and cannot be decided per document. Refused rather than
            // answered with every document that has a vector, which would be
            // a different query wearing the same name.
            Query::Knn { .. } => {
                return Err(wagon_core::WagonError::Query(
                    "`knn` needs the Tantivy engine: this one scores a document at a \
                     time and cannot keep the best k"
                        .into(),
                ))
            }
            Query::Term {
                field,
                value,
                case_insensitive,
            } => {
                let v = doc.get(field);
                // Folded on both sides when asked. The Tantivy engine does
                // this by looking the term up in the field's folded
                // subfield; here there is no index to consult, so the
                // comparison folds instead. Same answer, which is the point
                // of having two engines.
                let hit = if *case_insensitive {
                    let want = value.as_str().map(str::to_lowercase);
                    match want {
                        Some(want) => v
                            .iter_values()
                            .any(|item| item.as_str().is_some_and(|s| s.to_lowercase() == want)),
                        // case_insensitive on a non-string is meaningless
                        // rather than wrong, so it falls through to the
                        // ordinary comparison.
                        None => v.iter_values().any(|item| value_eq(item, value)),
                    }
                } else {
                    v.iter_values().any(|item| value_eq(item, value))
                };
                hit.then_some(1.0)
            }
            Query::Terms { field, values } => {
                let v = doc.get(field);
                values
                    .iter()
                    .any(|want| v.iter_values().any(|item| value_eq(item, want)))
                    .then_some(1.0)
            }
            Query::Range {
                field,
                gte,
                gt,
                lte,
                lt,
            } => {
                let v = doc.get(field);
                v.iter_values()
                    .any(|item| {
                        if item.is_null() {
                            return false;
                        }
                        let ok = |bound: &Option<Value>, f: fn(Ordering) -> bool| match bound {
                            None => true,
                            Some(b) => cmp_values(item, b).map(f).unwrap_or(false),
                        };
                        ok(gte, |o| o != Ordering::Less)
                            && ok(gt, |o| o == Ordering::Greater)
                            && ok(lte, |o| o != Ordering::Greater)
                            && ok(lt, |o| o == Ordering::Less)
                    })
                    .then_some(1.0)
            }
            Query::Exists { field } => {
                let present = doc.fields.get(field).map(|v| !v.is_null()).unwrap_or(false);
                present.then_some(1.0)
            }
            Query::Match {
                field,
                text,
                operator,
                fuzziness,
                boost,
                minimum_should_match,
                options,
            } => {
                let words = needles(text, options)?;
                if words.is_empty() {
                    return Ok(zero_terms(options, *boost));
                }
                let haystack = terms_of(&doc.get(field));
                let hits = words
                    .iter()
                    .filter(|w| has_word(&haystack, w, fuzziness.as_ref(), options))
                    .count();
                enough(operator, minimum_should_match, hits, words.len())
                    .then(|| hits as f32 * boost.unwrap_or(1.0))
            }
            Query::MultiMatch {
                fields,
                text,
                kind,
                slop,
                operator,
                fuzziness,
                tie_breaker,
                minimum_should_match,
                options,
            } => {
                if *kind == MultiMatchKind::CrossFields {
                    let words = needles(text, options)?;
                    if words.is_empty() {
                        return Ok(zero_terms(options, None));
                    }
                    let mut hits = 0;
                    let mut total = 0.0;
                    for word in &words {
                        let best = fields
                            .iter()
                            .filter(|fb| {
                                let haystack = terms_of(&doc.get(&fb.field));
                                has_word(&haystack, word, fuzziness.as_ref(), options)
                            })
                            .map(|fb| fb.boost)
                            .reduce(f32::max);
                        hits += usize::from(best.is_some());
                        total += best.unwrap_or(0.0);
                    }
                    return Ok(
                        enough(operator, minimum_should_match, hits, words.len()).then_some(total)
                    );
                }
                let mut scores = Vec::new();
                for fb in fields {
                    let (field, text, boost) = (fb.field.clone(), text.clone(), Some(fb.boost));
                    let options = options.clone();
                    let sub = match kind {
                        MultiMatchKind::Phrase => Query::Phrase {
                            field,
                            text,
                            slop: *slop,
                            boost,
                            options,
                        },
                        MultiMatchKind::PhrasePrefix => Query::PhrasePrefix {
                            field,
                            text,
                            boost,
                            options,
                        },
                        MultiMatchKind::BoolPrefix => Query::MatchBoolPrefix {
                            field,
                            text,
                            operator: operator.clone(),
                            fuzziness: *fuzziness,
                            minimum_should_match: minimum_should_match.clone(),
                            boost,
                            options,
                        },
                        MultiMatchKind::Match | MultiMatchKind::CrossFields => Query::Match {
                            field,
                            text,
                            operator: operator.clone(),
                            fuzziness: *fuzziness,
                            boost,
                            minimum_should_match: minimum_should_match.clone(),
                            options,
                        },
                    };
                    if let Some(s) = self.score(doc, &sub)? {
                        scores.push(s);
                    }
                }
                if scores.is_empty() {
                    None
                } else {
                    let tb = tie_breaker.unwrap_or(0.0);
                    let best = scores.iter().cloned().fold(f32::MIN, f32::max);
                    let rest: f32 = scores.iter().sum::<f32>() - best;
                    Some(best + rest * tb)
                }
            }
            Query::Phrase {
                field,
                text,
                slop,
                boost,
                options,
            } => {
                let words = needles(text, options)?;
                if words.is_empty() {
                    return Ok(zero_terms(options, *boost));
                }
                let haystack = terms_of(&doc.get(field));
                phrase_hit(&haystack, &words, *slop as usize, false).then(|| boost.unwrap_or(1.0))
            }
            Query::PhrasePrefix {
                field,
                text,
                boost,
                options,
            } => {
                let words = needles(text, options)?;
                if words.is_empty() {
                    return Ok(zero_terms(options, *boost));
                }
                let haystack = terms_of(&doc.get(field));
                phrase_hit(&haystack, &words, 0, true).then(|| boost.unwrap_or(1.0))
            }
            Query::MatchBoolPrefix {
                field,
                text,
                operator,
                fuzziness,
                minimum_should_match,
                boost,
                options,
            } => {
                let words = needles(text, options)?;
                // Every token is a term except the last, which matches as a
                // prefix -- the word still under the typist's cursor.
                let Some((last, finished)) = words.split_last() else {
                    return Ok(zero_terms(options, *boost));
                };
                let haystack = terms_of(&doc.get(field));
                let hits = finished
                    .iter()
                    .filter(|w| has_word(&haystack, w, fuzziness.as_ref(), options))
                    .count()
                    + usize::from(haystack.iter().any(|h| h.starts_with(last)));
                enough(operator, minimum_should_match, hits, words.len())
                    .then(|| boost.unwrap_or(1.0) * hits as f32)
            }
            Query::DisMax {
                queries,
                tie_breaker,
                boost,
            } => {
                // The best clause sets the score; the rest contribute only
                // `tie_breaker` of theirs, which is what separates near-ties
                // without letting a pile of weak matches beat one strong one.
                let mut scores: Vec<f32> = Vec::new();
                for q in queries {
                    if let Some(sc) = self.score(doc, q)? {
                        scores.push(sc);
                    }
                }
                if scores.is_empty() {
                    return Ok(None);
                }
                let best = scores.iter().cloned().fold(f32::MIN, f32::max);
                let rest: f32 = scores.iter().sum::<f32>() - best;
                Some((best + tie_breaker.unwrap_or(0.0) * rest) * boost.unwrap_or(1.0))
            }
            Query::Prefix {
                field,
                value,
                case_insensitive,
            } => {
                let fold = |s: &str| {
                    if *case_insensitive {
                        s.to_lowercase()
                    } else {
                        s.to_string()
                    }
                };
                let want = fold(value);
                keyword_of(&doc.get(field))
                    .iter()
                    .any(|k| fold(k).starts_with(&want))
                    .then_some(1.0)
            }
            Query::Fuzzy {
                field,
                value,
                fuzziness,
                transpositions,
                prefix_length,
            } => {
                let options = TextOptions {
                    prefix_length: *prefix_length,
                    transpositions: *transpositions,
                    ..Default::default()
                };
                let fuzziness = Some(fuzziness.unwrap_or_default());
                let v = doc.get(field);
                let hit = has_word(
                    &terms_of(&v),
                    &value.to_lowercase(),
                    fuzziness.as_ref(),
                    &options,
                ) || has_word(&keyword_of(&v), value, fuzziness.as_ref(), &options);
                hit.then_some(1.0)
            }
            Query::Regexp { field, pattern, .. } => {
                return Err(WagonError::Query(format!(
                    "the mem engine has no regexp matcher: regexp is compiled by wagon-query, \
                     against a real index. Run with --engine tantivy \
                     (field {field:?}, pattern {pattern:?})"
                )))
            }
            Query::Wildcard {
                field,
                pattern,
                case_insensitive,
            } => {
                let fold = |s: &str| {
                    if *case_insensitive {
                        s.to_lowercase()
                    } else {
                        s.to_string()
                    }
                };
                let p = fold(pattern);
                let hit = keyword_of(&doc.get(field))
                    .iter()
                    .any(|k| glob(&p, &fold(k)))
                    || terms_of(&doc.get(field)).iter().any(|t| glob(&p, &fold(t)));
                hit.then_some(1.0)
            }
            Query::Bool {
                must,
                should,
                filter,
                must_not,
                minimum_should_match,
            } => {
                let mut total = 0.0f32;
                for m in must {
                    match self.score(doc, m)? {
                        Some(s) => total += s,
                        None => return Ok(None),
                    }
                }
                for f in filter {
                    if self.score(doc, f)?.is_none() {
                        return Ok(None);
                    }
                }
                for n in must_not {
                    if self.score(doc, n)?.is_some() {
                        return Ok(None);
                    }
                }
                let mut matched_should = 0i32;
                for s in should {
                    if let Some(sc) = self.score(doc, s)? {
                        matched_should += 1;
                        total += sc;
                    }
                }
                let required = minimum_should_match.unwrap_or(
                    if must.is_empty() && filter.is_empty() && !should.is_empty() {
                        1
                    } else {
                        0
                    },
                );
                if matched_should < required {
                    return Ok(None);
                }
                Some(total)
            }
            Query::ConstScore { query, boost } => {
                self.score(doc, query)?.map(|_| boost.unwrap_or(1.0))
            }
            Query::Boost { query, boost } => self.score(doc, query)?.map(|s| s * boost),
            Query::ScriptScore {
                query,
                expr,
                mode,
                min_score,
            } => match self.score(doc, query)? {
                None => None,
                Some(inner) => {
                    let compiled = self.exprs.compile(expr)?;
                    let v = compiled.eval_score(&self.ctx(doc, inner as f64)) as f32;
                    let combined = match mode {
                        ScoreMode::Replace => v,
                        ScoreMode::Multiply => inner * v,
                        ScoreMode::Sum => inner + v,
                        ScoreMode::Min => inner.min(v),
                        ScoreMode::Max => inner.max(v),
                    };
                    match min_score {
                        Some(m) if combined < *m => None,
                        _ => Some(combined),
                    }
                }
            },
            Query::ScriptFilter { query, expr } => match self.score(doc, query)? {
                None => None,
                Some(inner) => {
                    let compiled = self.exprs.compile(expr)?;
                    compiled
                        .eval_bool(&self.ctx(doc, inner as f64))
                        .then_some(inner)
                }
            },
        })
    }

    /// Score plus a per-clause explanation tree.
    pub fn explain(&self, doc: &Document, q: &Query) -> Result<(Option<f32>, serde_json::Value)> {
        let s = self.score(doc, q)?;
        let kind = query_kind(q);
        let mut details = Vec::new();
        if let Query::Bool {
            must,
            should,
            filter,
            must_not,
            ..
        } = q
        {
            for (label, list) in [
                ("must", must),
                ("should", should),
                ("filter", filter),
                ("must_not", must_not),
            ] {
                for sub in list {
                    let (ss, se) = self.explain(doc, sub)?;
                    details.push(serde_json::json!({
                        "clause": label,
                        "matched": ss.is_some(),
                        "score": ss.unwrap_or(0.0),
                        "detail": se,
                    }));
                }
            }
        }
        Ok((
            s,
            serde_json::json!({
                "kind": kind,
                "matched": s.is_some(),
                "score": s.unwrap_or(0.0),
                "details": details,
            }),
        ))
    }

    pub fn sort_value(&self, doc: &Document, key: &SortKey, score: f32) -> Result<Value> {
        Ok(match key.field.as_str() {
            "_score" => Value::F64(score as f64),
            "_expr" => {
                let src = key.expr.as_deref().ok_or_else(|| {
                    WagonError::BadRequest("sort on _expr requires an `expr`".into())
                })?;
                let compiled = self.exprs.compile(src)?;
                Value::F64(compiled.eval_score(&self.ctx(doc, score as f64)))
            }
            "_id" => Value::Str(doc.id.clone()),
            f => {
                let v = doc.get(f);
                if v.is_null() {
                    let c = self.counters.get(&doc.id, f);
                    if c.is_null() {
                        self.counter_defaults.get(f).cloned().unwrap_or(Value::Null)
                    } else {
                        c
                    }
                } else {
                    v
                }
            }
        })
    }
}

fn query_kind(q: &Query) -> &'static str {
    match q {
        Query::MatchAll => "match_all",
        Query::MatchNone => "match_none",
        Query::Knn { .. } => "knn",
        Query::Term { .. } => "term",
        Query::Terms { .. } => "terms",
        Query::Range { .. } => "range",
        Query::Exists { .. } => "exists",
        Query::Match { .. } => "match",
        Query::MultiMatch { .. } => "multi_match",
        Query::Phrase { .. } => "phrase",
        Query::PhrasePrefix { .. } => "phrase_prefix",
        Query::MatchBoolPrefix { .. } => "match_bool_prefix",
        Query::DisMax { .. } => "dis_max",
        Query::Prefix { .. } => "prefix",
        Query::Fuzzy { .. } => "fuzzy",
        Query::Regexp { .. } => "regexp",
        Query::Wildcard { .. } => "wildcard",
        Query::Bool { .. } => "bool",
        Query::ConstScore { .. } => "const_score",
        Query::Boost { .. } => "boost",
        Query::ScriptScore { .. } => "script_score",
        Query::ScriptFilter { .. } => "script_filter",
    }
}

fn phrase_hit(haystack: &[String], needles: &[String], slop: usize, prefix_last: bool) -> bool {
    if needles.is_empty() {
        return false;
    }
    for start in 0..haystack.len() {
        let mut pos = start;
        let mut ok = true;
        for (i, n) in needles.iter().enumerate() {
            let last = i + 1 == needles.len();
            let window_end = (pos + slop + 1).min(haystack.len());
            let mut found = None;
            for (off, h) in haystack[pos..window_end].iter().enumerate() {
                let hit = if last && prefix_last {
                    h.starts_with(n)
                } else {
                    h == n
                };
                if hit {
                    found = Some(pos + off);
                    break;
                }
            }
            match found {
                Some(p) => pos = p + 1,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return true;
        }
    }
    false
}

/// Order two hits by the request's sort keys. `_score` descending is the default.
pub fn compare_hits(a: &Hit, b: &Hit, sort: &[SortKey]) -> Ordering {
    compare_order(a, b, sort).then_with(|| a.id.cmp(&b.id))
}

/// Whether `hit` ranks strictly after the position `search_after` names. A tie
/// on every key is a document the previous page may already have returned.
pub fn is_after(hit: &Hit, search_after: &[Value], sort: &[SortKey]) -> bool {
    let position = Hit {
        id: String::new(),
        score: search_after
            .first()
            .and_then(Value::as_f64)
            .unwrap_or(f64::NEG_INFINITY) as f32,
        source: None,
        sort_values: search_after.to_vec(),
        inner_hits: Vec::new(),
        highlight: Default::default(),
    };
    compare_order(hit, &position, sort) == Ordering::Greater
}

fn compare_order(a: &Hit, b: &Hit, sort: &[SortKey]) -> Ordering {
    if sort.is_empty() {
        return b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal);
    }
    for (i, key) in sort.iter().enumerate() {
        let av = a.sort_values.get(i).unwrap_or(&Value::Null);
        let bv = b.sort_values.get(i).unwrap_or(&Value::Null);
        // A missing value is the smallest one, as `wagon_collect::sort` has it:
        // first ascending and last descending, unless told to go last.
        let missing_last = key.missing_last || key.desc;
        let ord = match (av.is_null(), bv.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => {
                if missing_last {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (false, true) => {
                if missing_last {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, false) => {
                let c = cmp_values(av, bv).unwrap_or(Ordering::Equal);
                if key.desc {
                    c.reverse()
                } else {
                    c
                }
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// A bucket's own numbers, with its sub-aggregations over `members` added.
fn with_sub_aggs(
    mut bucket: serde_json::Value,
    aggs: &BTreeMap<String, Aggregation>,
    members: &[(&Document, f32)],
    matcher: &Matcher<'_>,
) -> Result<serde_json::Value> {
    for (name, agg) in aggs {
        bucket[name] = aggregate(name, agg, members, matcher)?;
    }
    Ok(bucket)
}

/// Compute one aggregation over the matched documents.
pub fn aggregate(
    name: &str,
    agg: &Aggregation,
    docs: &[(&Document, f32)],
    matcher: &Matcher<'_>,
) -> Result<serde_json::Value> {
    let numbers_of = |d: &Document, field: &str| -> Vec<f64> {
        let v = d.get(field);
        let v = if v.is_null() {
            matcher.counters.get(&d.id, field)
        } else {
            v
        };
        v.iter_values().filter_map(|x| x.as_f64()).collect()
    };
    let numeric = |field: &str| -> Vec<f64> {
        docs.iter()
            .flat_map(|(d, _)| numbers_of(d, field))
            .collect()
    };
    tracing::trace!(agg = name, "computing aggregation");
    Ok(match agg {
        Aggregation::Percentiles { field, .. } | Aggregation::PercentileRanks { field, .. } => {
            // The same sketch the Tantivy engine uses, so the two answer
            // alike: a test that passes here and fails there would be
            // measuring the engines rather than the aggregation.
            use wagon_collect::sketch::Percentiles;
            let mut sketch = Percentiles::default();
            for v in numeric(field) {
                sketch.push(v);
            }
            match agg {
                Aggregation::PercentileRanks { values, .. } => {
                    Percentiles::keyed(values, |v| sketch.rank(v))
                }
                Aggregation::Percentiles { percents, .. } => {
                    Percentiles::keyed(percents, |p| sketch.percentile(p))
                }
                _ => unreachable!("matched above"),
            }
        }
        Aggregation::DateHistogram {
            field,
            interval_ms,
            calendar,
            offset_ms,
            min_doc_count,
            aggs,
        } => {
            let cut = wagon_core::date::Buckets {
                interval_ms: *interval_ms,
                calendar: *calendar,
                offset_ms: *offset_ms,
            };
            cut.check()?;
            let mut grouped: BTreeMap<i64, Vec<(&Document, f32)>> = BTreeMap::new();
            for (d, s) in docs {
                // One document counts once per bucket, as in the Tantivy
                // engine: two values that floor together are one document.
                let starts: BTreeSet<i64> = numbers_of(d, field)
                    .into_iter()
                    .map(|v| cut.start(v.floor() as i64))
                    .collect();
                for at in starts {
                    grouped.entry(at).or_default().push((*d, *s));
                }
            }
            if let (0, Some(&first), Some(&last)) = (
                *min_doc_count,
                grouped.keys().next(),
                grouped.keys().next_back(),
            ) {
                let n = cut.at_most_between(first, last);
                let limit = wagon_core::limits::Limits::default().max_agg_buckets;
                if n > limit {
                    return Err(WagonError::TooCostly(format!(
                        "date_histogram would fill {n} buckets, over the limit of {limit}"
                    )));
                }
                for at in cut.between(first, last) {
                    grouped.entry(at).or_default();
                }
            }
            let mut buckets = Vec::new();
            for (at, members) in grouped {
                if members.len() as u64 >= *min_doc_count {
                    let bucket = serde_json::json!({"key": at, "doc_count": members.len()});
                    buckets.push(with_sub_aggs(bucket, aggs, &members, matcher)?);
                }
            }
            serde_json::json!({ "buckets": buckets })
        }
        Aggregation::Terms { field, size, aggs } => {
            // The documents of each bucket are kept, not just a count, so
            // sub-aggregations can be run over them. `BTreeMap` keeps the
            // keys ordered, which makes the tie-break below deterministic.
            let mut grouped: BTreeMap<String, Vec<(&Document, f32)>> = BTreeMap::new();
            for (d, s) in docs {
                // A set: a document is in a bucket once however often it
                // repeats the value.
                for k in BTreeSet::from_iter(keyword_of(&d.get(field))) {
                    grouped.entry(k).or_default().push((*d, *s));
                }
            }
            let mut buckets: Vec<_> = grouped.into_iter().collect();
            // Count descending, key ascending, matching the real engine.
            buckets.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
            let other = buckets.iter().skip(*size).map(|b| b.1.len() as u64).sum();
            buckets.truncate(*size);
            let mut out = Vec::with_capacity(buckets.len());
            for (key, members) in buckets {
                let bucket = serde_json::json!({"key": key, "doc_count": members.len()});
                out.push(with_sub_aggs(bucket, aggs, &members, matcher)?);
            }
            wagon_collect::aggs::terms_answer(out, other)
        }
        Aggregation::Range {
            field,
            ranges,
            aggs,
        } => {
            let mut buckets = Vec::with_capacity(ranges.len());
            for r in ranges {
                let members: Vec<(&Document, f32)> = docs
                    .iter()
                    .filter(|(d, _)| {
                        numbers_of(d, field).into_iter().any(|v| {
                            r.from.is_none_or(|from| v >= from) && r.to.is_none_or(|to| v < to)
                        })
                    })
                    .copied()
                    .collect();
                let side = |v: Option<f64>| v.map_or("*".to_string(), |v| v.to_string());
                let key = r
                    .key
                    .clone()
                    .unwrap_or_else(|| format!("{}-{}", side(r.from), side(r.to)));
                let bucket = serde_json::json!({
                    "key": key, "from": r.from, "to": r.to, "doc_count": members.len(),
                });
                buckets.push(with_sub_aggs(bucket, aggs, &members, matcher)?);
            }
            serde_json::json!({ "buckets": buckets })
        }
        Aggregation::Cardinality { field } => {
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for (d, _) in docs {
                for k in keyword_of(&d.get(field)) {
                    seen.insert(k);
                }
            }
            serde_json::json!({ "value": seen.len() })
        }
        Aggregation::TopHits { size } => {
            // Rendered exactly as the Tantivy engine renders it: `_id` and
            // `_score`, no `_source`. This engine has the bodies right here
            // and could fill them, which is the reason not to -- the two
            // engines exist to be compared, and one of them quietly
            // returning a richer shape is the comparison failing silently.
            // `_source` is filled above this, for both.
            let mut ranked: Vec<(&Document, f32)> = docs.to_vec();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
            let total = ranked.len() as u64;
            ranked.truncate(*size);
            let max_score = ranked.first().map(|(_, s)| *s);
            serde_json::json!({
                "hits": {
                    "total": {"value": total, "relation": "eq"},
                    "max_score": max_score,
                    "hits": ranked.iter().map(|(d, sc)| serde_json::json!({
                        "_id": d.id.to_string(),
                        "_score": sc,
                    })).collect::<Vec<_>>(),
                }
            })
        }
        Aggregation::ValueCount { field } => {
            let count: usize = docs
                .iter()
                .map(|(d, _)| d.get(field).iter_values().filter(|v| !v.is_null()).count())
                .sum();
            serde_json::json!({ "value": count })
        }
        Aggregation::Stats { field } => {
            let vals = numeric(field);
            let count = vals.len();
            let sum: f64 = vals.iter().sum();
            serde_json::json!({
                "count": count,
                "sum": sum,
                "min": vals.iter().cloned().fold(f64::INFINITY, f64::min).is_finite()
                    .then(|| vals.iter().cloned().fold(f64::INFINITY, f64::min)),
                "max": vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max).is_finite()
                    .then(|| vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max)),
                "avg": (count > 0).then_some(sum / count as f64),
            })
        }
        Aggregation::Filter { query, aggs } => {
            let mut kept = Vec::new();
            for (d, s) in docs {
                if matcher.score(d, query)?.is_some() {
                    kept.push((*d, *s));
                }
            }
            let bucket = serde_json::json!({"doc_count": kept.len()});
            with_sub_aggs(bucket, aggs, &kept, matcher)?
        }
        Aggregation::Filters {
            buckets,
            aggs,
            anonymous,
        } => {
            // One bucket per filter, each over the same documents: a
            // document matching two filters is counted in both.
            let mut rendered = Vec::with_capacity(buckets.len());
            for b in buckets {
                let mut kept = Vec::new();
                for (d, s) in docs {
                    if matcher.score(d, &b.query)?.is_some() {
                        kept.push((*d, *s));
                    }
                }
                let bucket = serde_json::json!({"doc_count": kept.len()});
                rendered.push((b.key.clone(), with_sub_aggs(bucket, aggs, &kept, matcher)?));
            }
            if *anonymous {
                serde_json::json!({
                    "buckets": rendered.into_iter().map(|(_, v)| v).collect::<Vec<_>>()
                })
            } else {
                let map: serde_json::Map<String, serde_json::Value> =
                    rendered.into_iter().collect();
                serde_json::json!({ "buckets": serde_json::Value::Object(map) })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_splits_and_lowercases() {
        let t: Vec<String> = tokenize("Hello, World!").into_iter().map(|x| x.0).collect();
        assert_eq!(t, vec!["hello", "world"]);
    }

    #[test]
    fn tokenizer_keeps_indic_letters() {
        let t: Vec<String> = tokenize("నమస్తే ప్రపంచం").into_iter().map(|x| x.0).collect();
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn phrase_prefix_matches_last_token_as_prefix() {
        let hay: Vec<String> = ["the", "quick", "brown", "fox"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let needles: Vec<String> = ["quick", "bro"].iter().map(|s| s.to_string()).collect();
        assert!(phrase_hit(&hay, &needles, 0, true));
        assert!(!phrase_hit(&hay, &needles, 0, false));
    }

    #[test]
    fn glob_handles_star_and_question() {
        assert!(glob("wa*d", "wagond"));
        assert!(glob("w?gon*", "wagond"));
        assert!(!glob("wa?d", "wagond"));
    }

    #[test]
    fn levenshtein_is_symmetric_and_zero_on_equal() {
        assert_eq!(levenshtein("wagon", "wagon", true), 0);
        for (transpositions, edits) in [(false, 2), (true, 1)] {
            assert_eq!(levenshtein("wagon", "wgaon", transpositions), edits);
            assert_eq!(levenshtein("wgaon", "wagon", transpositions), edits);
        }
    }
}
