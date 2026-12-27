//! The compiler: one Wagon [`Query`] in, one Tantivy query out.

use std::ops::Bound;

use tantivy::query::{
    AllQuery, BooleanQuery, ConstScoreQuery, EmptyQuery, ExistsQuery, Occur, Query as TQuery,
    RangeQuery, RegexQuery, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption, Term};
use wagon_core::query::Query;
use wagon_core::schema::{FieldDef, FieldType};
use wagon_core::{Result, Value, WagonError};
use wagon_expr::Expr;

use wagon_index::SubField;

use crate::coerce::{term_for, to_bool, to_millis};
use crate::ctx::QueryCtx;
use crate::guarded::{clause, excluded};
use crate::patterns::{check_pattern_len, prefix_to_regex, wildcard_to_regex};
use crate::script::{ScriptQuery, ScriptRuntime};
use crate::terms_bitmap::{TermsBitmapQuery, TERMS_BITMAP_THRESHOLD};
use crate::text::{
    apply_boost, compile_match, compile_match_bool_prefix, compile_multi_match, compile_phrase,
    compile_phrase_prefix, Words,
};

/// Compile a Wagon query into a Tantivy query against one index.
///
/// Every variant of [`Query`] is handled. Bad input — an unknown field, a value
/// that cannot be coerced, a malformed pattern, an expression that will not
/// compile — comes back as [`WagonError::Query`] or [`WagonError::Expr`]. Nothing
/// here panics on user input.
pub fn compile(query: &Query, ctx: &QueryCtx) -> Result<Box<dyn TQuery>> {
    match query {
        Query::MatchAll => Ok(Box::new(AllQuery)),
        Query::MatchNone => Ok(Box::new(EmptyQuery)),

        Query::Term {
            field,
            value,
            case_insensitive,
        } => {
            let (handle, def) = ctx.resolve(field)?;
            // Only a string has a case. Folding a number or a boolean is
            // meaningless rather than contradictory, so the flag is ignored
            // there rather than refused -- otherwise a caller that sets it
            // once across a generated query would have to special-case
            // every numeric clause.
            if let (true, Some(s)) = (*case_insensitive, value.as_str()) {
                // The same folded subfield `prefix`, `regexp` and `wildcard`
                // use, found the same way, so the four agree about what
                // case-insensitive means and about which mappings support
                // it. `term` read this key and discarded it, which answered
                // a lowercased needle with the case-sensitive match: no
                // hits, no error, nothing to see.
                let target = pattern_target(ctx, field, true)?;
                let term = Term::from_field_text(target.field, &s.to_lowercase());
                return Ok(Box::new(TermQuery::new(term, record_option(def))));
            }
            if fraction(def, value).is_some() {
                return Ok(Box::new(EmptyQuery));
            }
            if let Some(at) = this_instant(handle, def, value) {
                return at;
            }
            let term = term_for(handle, def, value)?;
            let query = Box::new(TermQuery::new(term, record_option(def)));
            // How rare a number is says nothing about how well it matches.
            Ok(match def.ftype {
                FieldType::Text { .. } | FieldType::Keyword { .. } | FieldType::Bool => query,
                _ => Box::new(ConstScoreQuery::new(query, 1.0)),
            })
        }

        Query::Terms { field, values } => compile_terms(ctx, field, values),

        Query::Knn {
            field,
            vector,
            k,
            num_candidates,
        } => {
            let (_, def) = ctx.resolve(field)?;
            let wagon_core::FieldType::DenseVector { dims, similarity } = &def.ftype else {
                return Err(wagon_core::WagonError::Query(format!(
                    "field {field:?} is not a dense_vector, and a `knn` query needs \
                     one: it ranks by distance in a space a scalar field does not have"
                )));
            };
            if *k == 0 {
                return Err(wagon_core::WagonError::Query(format!(
                    "`knn` on {field:?} asks for 0 neighbours, which matches nothing. \
                     Use `match_none` if that is the intent"
                )));
            }
            let v = crate::knn::query_vector(field, vector, *dims)?;
            let slot = ctx.fields.fast_slot(field).ok_or_else(|| {
                wagon_core::WagonError::Query(format!(
                    "field {field:?} is a dense_vector but is not fast in this index, \
                     so its values cannot be read while scoring"
                ))
            })?;
            Ok(Box::new(
                crate::knn::KnnQuery::new(ctx.fields.clone(), slot, v, *similarity, *k)
                    .with_graphs(field, ctx.graphs.clone(), *num_candidates)
                    .with_rescore(ctx.rescore),
            ))
        }

        Query::Range {
            field,
            gte,
            gt,
            lte,
            lt,
        } => compile_range(
            ctx,
            field,
            gte.as_ref(),
            gt.as_ref(),
            lte.as_ref(),
            lt.as_ref(),
        ),

        Query::Exists { field } => compile_exists(ctx, field),

        Query::Match {
            field,
            text,
            operator,
            fuzziness,
            boost,
            minimum_should_match,
            options,
        } => {
            let words = Words {
                operator: operator.as_deref(),
                fuzziness: fuzziness.as_ref(),
                minimum: minimum_should_match.as_ref(),
                options,
            };
            compile_match(ctx, field, text, &words, *boost)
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
            let words = Words {
                operator: operator.as_deref(),
                fuzziness: fuzziness.as_ref(),
                minimum: minimum_should_match.as_ref(),
                options,
            };
            compile_multi_match(ctx, fields, text, *kind, *slop, &words, *tie_breaker)
        }

        Query::Phrase {
            field,
            text,
            slop,
            boost,
            options,
        } => compile_phrase(ctx, field, text, *slop, options, *boost),

        Query::PhrasePrefix {
            field,
            text,
            boost,
            options,
        } => compile_phrase_prefix(ctx, field, text, options, *boost),
        Query::MatchBoolPrefix {
            field,
            text,
            operator,
            fuzziness,
            minimum_should_match,
            boost,
            options,
        } => {
            let words = Words {
                operator: operator.as_deref(),
                fuzziness: fuzziness.as_ref(),
                minimum: minimum_should_match.as_ref(),
                options,
            };
            compile_match_bool_prefix(ctx, field, text, &words, *boost)
        }
        Query::DisMax {
            queries,
            tie_breaker,
            boost,
        } => {
            let compiled = queries
                .iter()
                .map(|q| compile(q, ctx).map(clause))
                .collect::<Result<Vec<_>>>()?;
            if compiled.is_empty() {
                return Ok(Box::new(tantivy::query::EmptyQuery));
            }
            let dis_max = tantivy::query::DisjunctionMaxQuery::with_tie_breaker(
                compiled,
                tie_breaker.unwrap_or(0.0),
            );
            Ok(crate::text::apply_boost(Box::new(dis_max), *boost))
        }

        Query::Prefix {
            field,
            value,
            case_insensitive,
        } => {
            let target = pattern_target(ctx, field, *case_insensitive)?;
            let literal = if target.fold {
                value.to_lowercase()
            } else {
                value.clone()
            };
            regex_query(&prefix_to_regex(&literal)?, target.field)
        }

        Query::Fuzzy {
            field,
            value,
            fuzziness,
            transpositions,
            prefix_length,
        } => compile_fuzzy(
            ctx,
            field,
            value,
            fuzziness.as_ref(),
            *transpositions,
            *prefix_length,
        ),

        Query::Regexp {
            field,
            pattern,
            case_insensitive,
        } => {
            let target = pattern_target(ctx, field, *case_insensitive)?;
            check_pattern_len(pattern)?;
            // Only the pattern's *literals* can be folded safely, and we cannot
            // see them from here, so the whole pattern is lowercased against the
            // folded subfield. That is the same bargain other engines make.
            let source = if target.fold {
                pattern.to_lowercase()
            } else {
                pattern.clone()
            };
            regex_query(&source, target.field)
        }

        Query::Wildcard {
            field,
            pattern,
            case_insensitive,
        } => {
            let target = pattern_target(ctx, field, *case_insensitive)?;
            let source = if target.fold {
                pattern.to_lowercase()
            } else {
                pattern.clone()
            };
            regex_query(&wildcard_to_regex(&source)?, target.field)
        }

        Query::Bool {
            must,
            should,
            filter,
            must_not,
            minimum_should_match,
        } => compile_bool(ctx, must, should, filter, must_not, *minimum_should_match),

        Query::ConstScore { query, boost } => {
            let inner = compile(query, ctx)?;
            Ok(Box::new(ConstScoreQuery::new(inner, boost.unwrap_or(1.0))))
        }

        Query::Boost { query, boost } => {
            let inner = compile(query, ctx)?;
            Ok(apply_boost(inner, Some(*boost)))
        }

        Query::ScriptScore {
            query,
            expr,
            mode,
            min_score,
        } => {
            let inner = compile(query, ctx)?;
            let compiled = compile_expr(ctx, expr)?;
            Ok(Box::new(ScriptQuery::score(
                inner,
                compiled,
                *mode,
                *min_score,
                ScriptRuntime::new(ctx),
            )))
        }

        Query::ScriptFilter { query, expr } => {
            let inner = compile(query, ctx)?;
            let compiled = compile_expr(ctx, expr)?;
            Ok(Box::new(ScriptQuery::filter(
                inner,
                compiled,
                ScriptRuntime::new(ctx),
            )))
        }
    }
}

/// Compile an expression with the index's names bound, so a bare `likes`
/// resolves to a counter read at compile time rather than costing a
/// field-then-counter-then-param lookup per document.
fn compile_expr(ctx: &QueryCtx, source: &str) -> Result<Expr> {
    let bindings = ScriptRuntime::bindings(&ctx.schema, &ctx.params);
    Expr::compile_with(source, &bindings)
}

/// Text fields carry frequencies worth scoring with; everything else is indexed
/// as plain doc ids.
fn record_option(def: &FieldDef) -> IndexRecordOption {
    match def.ftype {
        FieldType::Text { .. } => IndexRecordOption::WithFreqs,
        _ => IndexRecordOption::Basic,
    }
}

/// `terms`.
///
/// An empty list matches nothing — not everything. Every document found scores
/// 1, as in OpenSearch: short lists are a disjunction of term queries, and
/// those longer than [`TERMS_BITMAP_THRESHOLD`] a [`TermsBitmapQuery`].
fn compile_terms(ctx: &QueryCtx, field: &str, values: &[Value]) -> Result<Box<dyn TQuery>> {
    if values.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }
    let (handle, def) = ctx.resolve(field)?;
    let mut terms = Vec::with_capacity(values.len());
    let instants: Vec<_> = values
        .iter()
        .map_while(|v| this_instant(handle, def, v))
        .collect::<Result<_>>()?;
    if !instants.is_empty() {
        return Ok(Box::new(ConstScoreQuery::new(
            Box::new(BooleanQuery::union(instants)),
            1.0,
        )));
    }
    for value in values {
        if fraction(def, value).is_none() {
            terms.push(term_for(handle, def, value)?);
        }
    }
    if terms.len() > TERMS_BITMAP_THRESHOLD {
        return Ok(Box::new(TermsBitmapQuery::new(handle, terms)));
    }
    let option = record_option(def);
    let clauses: Vec<Box<dyn TQuery>> = terms
        .into_iter()
        .map(|term| Box::new(TermQuery::new(term, option)) as Box<dyn TQuery>)
        .collect();
    Ok(Box::new(ConstScoreQuery::new(
        Box::new(BooleanQuery::union(clauses)),
        1.0,
    )))
}

/// The documents of one instant, where the field is a date that has a column.
///
/// The inverted index holds dates to the second, so looked up there an instant
/// also finds the others of its second.
fn this_instant(handle: Field, def: &FieldDef, value: &Value) -> Option<Result<Box<dyn TQuery>>> {
    if !(def.fast && matches!(def.ftype, FieldType::Date)) {
        return None;
    }
    Some(to_millis(value).map(|ms| {
        let term = Term::from_field_date(handle, wagon_index::instant(ms));
        let only = RangeQuery::new(Bound::Included(term.clone()), Bound::Included(term));
        Box::new(ConstScoreQuery::new(Box::new(only), 1.0)) as Box<dyn TQuery>
    }))
}

/// A number with a fractional part, asked of a field of whole ones. No document
/// holds it, and it must not be cut down to one that some do.
fn fraction(def: &FieldDef, value: &Value) -> Option<f64> {
    if !matches!(def.ftype, FieldType::I64 | FieldType::U64) {
        return None;
    }
    let number = match value {
        Value::F64(f) => *f,
        Value::Str(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    (number.is_finite() && number.fract() != 0.0).then_some(number)
}

/// `range` on numeric, date and keyword fields.
///
/// **Keyword ranges compare lexicographically**, byte by byte over the UTF-8 of
/// the term — not numerically and not by collation. `{"gte": "9"}` therefore
/// excludes `"10"`, and `"Z"` sorts before `"a"`. If you need numeric ordering,
/// declare the field numeric.
///
/// **Date ranges are second-granular.** Tantivy truncates indexed date terms to
/// whole seconds (`DATE_TIME_PRECISION_INDEXED`) whatever precision the field
/// asks for; that setting governs only the fast field, which `wagon-index` keeps
/// at milliseconds. A bound is therefore floored to the start of its second, so
/// `{"lt": 1500}` behaves as `{"lt": 1000}`. Bounds on whole seconds are exact;
/// sub-second date ranges are not expressible. Expression ranking, which reads
/// the fast field, still sees full millisecond values.
fn compile_range(
    ctx: &QueryCtx,
    field: &str,
    gte: Option<&Value>,
    gt: Option<&Value>,
    lte: Option<&Value>,
    lt: Option<&Value>,
) -> Result<Box<dyn TQuery>> {
    let (handle, def) = ctx.resolve(field)?;
    if gte.is_some() && gt.is_some() {
        return Err(WagonError::Query(format!(
            "range on {field} sets both gte and gt"
        )));
    }
    if lte.is_some() && lt.is_some() {
        return Err(WagonError::Query(format!(
            "range on {field} sets both lte and lt"
        )));
    }
    if matches!(def.ftype, FieldType::Bool) && [gte, gt, lte, lt].iter().any(Option::is_some) {
        return bool_range(handle, def, [gte, gt, lte, lt]);
    }
    // The inverted index holds dates to the second and the column to the
    // millisecond. A range over a fast field reads the column, and a bound cut
    // to the second would leave out the last second of a day.
    let bound = |v: &Value| match def.ftype {
        FieldType::Date if def.fast => Ok(Term::from_field_date(
            handle,
            wagon_index::instant(to_millis(v)?),
        )),
        _ => term_for(handle, def, v),
    };
    // Between two whole numbers: the next one up is the first that is over it,
    // and the next one down the last that is under it.
    let up = |v: &Value| fraction(def, v).map(|f| bound(&Value::F64(f.ceil())));
    let down = |v: &Value| fraction(def, v).map(|f| bound(&Value::F64(f.floor())));
    let lower = match (gte, gt) {
        (Some(v), _) | (_, Some(v)) if up(v).is_some() => Bound::Included(up(v).unwrap()?),
        (Some(v), _) => Bound::Included(bound(v)?),
        (_, Some(v)) => Bound::Excluded(bound(v)?),
        _ => Bound::Unbounded,
    };
    let upper = match (lte, lt) {
        (Some(v), _) | (_, Some(v)) if down(v).is_some() => Bound::Included(down(v).unwrap()?),
        (Some(v), _) => Bound::Included(bound(v)?),
        (_, Some(v)) => Bound::Excluded(bound(v)?),
        _ => Bound::Unbounded,
    };
    if matches!(lower, Bound::Unbounded) && matches!(upper, Bound::Unbounded) {
        return Err(WagonError::Query(format!(
            "range on {field} needs at least one of gte, gt, lte, lt"
        )));
    }
    Ok(Box::new(RangeQuery::new(lower, upper)))
}

/// `range` on a boolean field, where false comes before true. The column that a
/// range is read from has no order for booleans, and asking it is an error.
fn bool_range(
    handle: Field,
    def: &FieldDef,
    [gte, gt, lte, lt]: [Option<&Value>; 4],
) -> Result<Box<dyn TQuery>> {
    let read = |v: Option<&Value>| match v {
        // 20 is not true in any order.
        Some(Value::I64(_) | Value::U64(_) | Value::F64(_)) => Err(WagonError::Query(
            "a range on a boolean field is between true and false, not numbers".into(),
        )),
        v => v.map(to_bool).transpose(),
    };
    let (gte, gt, lte, lt) = (read(gte)?, read(gt)?, read(lte)?, read(lt)?);
    let mut found: Vec<Box<dyn TQuery>> = Vec::new();
    for b in [false, true] {
        if gte.is_none_or(|v| b >= v)
            && gt.is_none_or(|v| b & !v)
            && lte.is_none_or(|v| b <= v)
            && lt.is_none_or(|v| !b & v)
        {
            let term = Term::from_field_bool(handle, b);
            found.push(Box::new(TermQuery::new(term, record_option(def))));
        }
    }
    Ok(match found.len() {
        0 => Box::new(EmptyQuery),
        1 => found.remove(0),
        _ => Box::new(ConstScoreQuery::new(
            Box::new(BooleanQuery::union(found)),
            1.0,
        )),
    })
}

/// `exists`.
///
/// Reads the columnar store when the field is declared `fast`, which is exact and
/// cheap. For a text or keyword field that is indexed but not fast it falls back
/// to streaming the term dictionary, which is correct but costs a dictionary
/// scan. A non-fast numeric field cannot answer the question at all.
fn compile_exists(ctx: &QueryCtx, field: &str) -> Result<Box<dyn TQuery>> {
    // Every document has one, and it is not under this name in the index.
    if field == "_id" {
        return Ok(Box::new(AllQuery));
    }
    let mapped = ctx.mapped(field)?;
    if mapped.def.fast {
        return Ok(Box::new(ExistsQuery::new(field.to_string(), false)));
    }
    match mapped.def.ftype {
        FieldType::Text { .. } | FieldType::Keyword { .. } if mapped.def.indexed => {
            regex_query(".*", mapped.field)
        }
        // wagon-schema owns the "declare it fast" message, so the caller gets the
        // same wording here as from a sort or an aggregation.
        _ => Err(wagon_schema::require_fast(&ctx.schema, field)
            .err()
            .unwrap_or_else(|| WagonError::Query(format!("exists on {field} is not supported")))),
    }
}

fn compile_fuzzy(
    ctx: &QueryCtx,
    field: &str,
    value: &str,
    fuzziness: Option<&wagon_core::query::Fuzziness>,
    transpositions: Option<bool>,
    prefix_length: u32,
) -> Result<Box<dyn TQuery>> {
    let (handle, def) = ctx.resolve(field)?;
    if !matches!(
        def.ftype,
        FieldType::Text { .. } | FieldType::Keyword { .. }
    ) {
        return Err(WagonError::Query(format!(
            "fuzzy needs a text or keyword field; {field} is {:?}",
            def.ftype
        )));
    }
    let fuzziness = fuzziness.copied().unwrap_or_default();
    // Tiered by the *term's* length: 0 edits under 5 characters, 1 under 10,
    // 2 at or above. Counted in characters, not bytes, so Indic scripts tier the
    // same way Latin ones do.
    let distance = fuzziness.distance_for(value.chars().count());
    if distance == 0 {
        let term = Term::from_field_text(handle, value);
        return Ok(Box::new(TermQuery::new(term, record_option(def))));
    }
    Ok(crate::fuzzy::fuzzy_term(
        handle,
        value,
        distance,
        transpositions.unwrap_or(true),
        prefix_length,
    ))
}

/// Which physical field a pattern query should run against.
struct PatternTarget {
    field: Field,
    /// Whether the pattern itself must be lowercased to match what is indexed.
    fold: bool,
}

fn pattern_target(ctx: &QueryCtx, name: &str, case_insensitive: bool) -> Result<PatternTarget> {
    let (handle, def) = ctx.resolve(name)?;
    if !matches!(
        def.ftype,
        FieldType::Text { .. } | FieldType::Keyword { .. }
    ) {
        return Err(WagonError::Query(format!(
            "pattern queries need a text or keyword field; {name} is {:?}",
            def.ftype
        )));
    }
    if !case_insensitive {
        return Ok(PatternTarget {
            field: handle,
            fold: false,
        });
    }
    // The folded subfield, when wagon-index wrote one.
    if let Some(lower) = ctx.fields.subfield(name, SubField::Lower) {
        return Ok(PatternTarget {
            field: lower,
            fold: true,
        });
    }
    // A text field's analyzer folds at index time, so its main field already is
    // the case-insensitive view. This is not a silent fall back to a
    // case-sensitive field: the terms really are folded.
    if matches!(def.ftype, FieldType::Text { .. }) {
        return Ok(PatternTarget {
            field: handle,
            fold: true,
        });
    }
    Err(WagonError::BadRequest(format!(
        "case_insensitive on keyword field {name} needs its folded subfield; \
         declare the field with \"lowercase\": true"
    )))
}

/// Build a regex query, turning every automaton-compiler complaint into
/// `WagonError::Query`. Tantivy rejects a pattern whose DFA would exceed its size
/// budget, so a hostile pattern fails fast instead of running away.
pub(crate) fn regex_query(pattern: &str, field: Field) -> Result<Box<dyn TQuery>> {
    check_pattern_len(pattern)?;
    RegexQuery::from_pattern(pattern, field)
        .map(|q| Box::new(q) as Box<dyn TQuery>)
        .map_err(|e| WagonError::Query(format!("bad pattern {pattern:?}: {e}")))
}

/// `bool`.
///
/// `filter` clauses are required but wrapped so they contribute exactly zero to
/// the score, which is the whole point of having them separate from `must`.
fn compile_bool(
    ctx: &QueryCtx,
    must: &[Query],
    should: &[Query],
    filter: &[Query],
    must_not: &[Query],
    minimum_should_match: Option<i32>,
) -> Result<Box<dyn TQuery>> {
    if must.is_empty() && should.is_empty() && filter.is_empty() && must_not.is_empty() {
        return Ok(Box::new(AllQuery));
    }
    let mut clauses: Vec<(Occur, Box<dyn TQuery>)> =
        Vec::with_capacity(must.len() + should.len() + filter.len() + must_not.len() + 1);
    let alone = must.len() + should.len() + filter.len() + must_not.len() == 1;
    let scoring = |q: &Query| -> Result<Box<dyn TQuery>> {
        let inner = compile(q, ctx)?;
        // The quickest answer to one clause is its own.
        Ok(if alone { inner } else { clause(inner) })
    };
    for q in must {
        clauses.push((Occur::Must, scoring(q)?));
    }
    for q in filter {
        let inner = compile(q, ctx)?;
        clauses.push((Occur::Must, Box::new(ConstScoreQuery::new(inner, 0.0))));
    }
    for q in should {
        clauses.push((Occur::Should, scoring(q)?));
    }
    for q in must_not {
        clauses.push((Occur::MustNot, excluded(compile(q, ctx)?)));
    }
    // A bool made only of must_not clauses needs something positive to subtract
    // from, otherwise there is nothing to iterate.
    if must.is_empty() && should.is_empty() && filter.is_empty() {
        clauses.push((
            Occur::Must,
            Box::new(ConstScoreQuery::new(Box::new(AllQuery), 0.0)),
        ));
    }
    match minimum_should_match {
        None => Ok(Box::new(BooleanQuery::new(clauses))),
        Some(raw) => {
            let required = resolve_minimum_should_match(raw, should.len());
            Ok(Box::new(BooleanQuery::with_minimum_required_clauses(
                clauses, required,
            )))
        }
    }
}

/// `minimum_should_match`: positive is a count, negative is "all but N".
///
/// Both are clamped into `0..=should_count`, so `-5` with three should clauses
/// means none are required rather than a negative requirement, and `9` with three
/// means all three.
pub(crate) fn resolve_minimum_should_match(raw: i32, should_count: usize) -> usize {
    let count = should_count as i64;
    let resolved = if raw < 0 {
        count + i64::from(raw)
    } else {
        i64::from(raw)
    };
    resolved.clamp(0, count) as usize
}

#[cfg(test)]
mod tests {
    use super::resolve_minimum_should_match;

    #[test]
    fn minimum_should_match_counts_and_all_but_n() {
        assert_eq!(resolve_minimum_should_match(2, 3), 2);
        assert_eq!(resolve_minimum_should_match(-1, 3), 2);
        assert_eq!(resolve_minimum_should_match(-2, 3), 1);
        assert_eq!(resolve_minimum_should_match(-5, 3), 0);
        assert_eq!(resolve_minimum_should_match(9, 3), 3);
        assert_eq!(resolve_minimum_should_match(0, 3), 0);
    }
}
