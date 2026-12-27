//! `function_score` functions that are not scripts.
//!
//! A `function_score` with no script is the ordinary way to say "rank documents
//! matching this higher" or "rank by this number". Both are already expressible
//! in Wagon, which scores with expressions over fast fields, so refusing them
//! would turn a solved problem into a migration.
//!
//! # Why a filter can become an expression
//!
//! `{"filter": {"term": {"active": true}}, "weight": 2}` reads as: multiply the
//! score by 2 where `active` is true, and by 1 everywhere else. Wagon's scoring
//! expressions see the same fast fields the filter would test, so this is
//! `(field("active") == true) ? 2 : 1` -- not an approximation of the
//! Elasticsearch behaviour but the same arithmetic on the same values.
//!
//! That holds only while the filter is a predicate over stored values. A filter
//! that is a full-text query asks which documents *match*, which an expression
//! cannot answer, and those are refused by name rather than approximated.

use serde_json::Value;
use wagon_core::query::Query;
use wagon_core::{Result, WagonError};

use crate::query::{only_keys, translate_query_at, Ctx};

/// One function: what it is worth, and to which documents.
struct Function {
    /// `None` where it applies to every document.
    when: Option<String>,
    value: String,
    /// What it counts for in an average.
    weight: f64,
}

/// Build one scoring expression from a `functions` array.
///
/// `score_mode` says how the functions combine with each other; the caller
/// handles `boost_mode`, which says how the result combines with the query.
///
/// A function whose filter a document does not pass takes no part in the
/// combination, and a document that passes none of them gets 1 whatever the
/// mode: its score is left alone.
pub fn functions_to_expr(functions: &[Value], score_mode: &str, ctx: &Ctx) -> Result<String> {
    if functions.is_empty() {
        return Err(bad("`function_score` has an empty `functions` list"));
    }
    let functions = functions
        .iter()
        .map(|f| one_function(f, ctx))
        .collect::<Result<Vec<_>>>()?;

    // Each function's value, or `neutral` where it does not apply.
    let joined = |neutral: &str, with: &str| {
        functions
            .iter()
            .map(|f| match &f.when {
                Some(cond) => format!("(({cond}) ? {} : {neutral})", f.value),
                None => f.value.clone(),
            })
            .collect::<Vec<_>>()
            .join(with)
    };
    // Only where some function applies, and 1 elsewhere.
    let conditions: Option<Vec<&str>> = functions.iter().map(|f| f.when.as_deref()).collect();
    let where_any = |combined: String| match &conditions {
        None => combined,
        Some(all) => format!("(({}) ? {combined} : 1.0)", all.join(" || ")),
    };

    Ok(match score_mode {
        "multiply" => format!("({})", joined("1.0", " * ")),
        "sum" => where_any(format!("({})", joined("0.0", " + "))),
        // One that applies to every document is not averaged with anything, and
        // its weight multiplies.
        "avg" if functions.len() == 1 && functions[0].when.is_none() => {
            format!("({})", functions[0].value)
        }
        "avg" => {
            let weights: Vec<String> = functions
                .iter()
                .map(|f| match &f.when {
                    Some(cond) => format!("(({cond}) ? {} : 0.0)", fmt(f.weight)),
                    None => fmt(f.weight),
                })
                .collect();
            let weights = weights.join(" + ");
            // Weights that add up to nothing leave the score alone as well.
            format!(
                "((({weights}) == 0.0) ? 1.0 : (({}) / ({weights})))",
                joined("0.0", " + ")
            )
        }
        // The first whose filter passes, which is not the first in the list.
        "first" => functions
            .iter()
            .rev()
            .fold("1.0".to_string(), |rest, f| match &f.when {
                Some(cond) => format!("(({cond}) ? {} : {rest})", f.value),
                None => format!("({})", f.value),
            }),
        "max" => where_any(format!("max({}, {LOWEST})", joined(LOWEST, ", "))),
        "min" => where_any(format!("min({}, {HIGHEST})", joined(HIGHEST, ", "))),
        other => {
            return Err(bad(format!(
                "score_mode `{other}` is not one of multiply, sum, avg, first, max and min"
            )))
        }
    })
}

/// Beyond any score, which is an `f32`. They stand for "does not apply" where
/// the best of several is taken.
const LOWEST: &str = "-1.0e39";
const HIGHEST: &str = "1.0e39";

fn one_function(f: &Value, ctx: &Ctx) -> Result<Function> {
    let known = ["filter", "weight", "field_value_factor", "script_score"];
    if let Some(key) = f
        .as_object()
        .and_then(|o| o.keys().find(|k| !known.contains(&k.as_str())))
    {
        return Err(bad(format!(
            "`function_score` has no function `{key}` here; Wagon implements `weight`, \
             `field_value_factor` and `script_score`"
        )));
    }
    let weight = match f.get("weight") {
        None | Some(Value::Null) => None,
        Some(w) => Some(
            w.as_f64()
                .ok_or_else(|| bad(format!("`weight` must be a number, found {w}")))?,
        ),
    };
    let own =
        match (f.get("field_value_factor"), f.get("script_score")) {
            (Some(_), Some(_)) => return Err(bad(
                "a `function_score` function is one of `field_value_factor` and `script_score`, \
                 not both",
            )),
            (Some(fvf), None) => Some(field_value_factor(fvf)?),
            (None, Some(script)) => {
                only_keys("script_score", script, &["script"])?;
                let script = script
                    .get("script")
                    .ok_or_else(|| bad("`script_score` needs a `script`"))?;
                Some(format!("({})", script_to_expr("script_score", script)?))
            }
            (None, None) => None,
        };
    let value =
        match (own, weight) {
            (Some(expr), Some(w)) => format!("(({expr}) * {})", fmt(w)),
            (Some(expr), None) => expr,
            (None, Some(w)) => fmt(w),
            (None, None) => return Err(bad(
                "this `function_score` function says nothing about a score: it has no `weight`, \
                 no `field_value_factor` and no `script_score`",
            )),
        };
    Ok(Function {
        when: match f.get("filter") {
            None | Some(Value::Null) => None,
            Some(filter) => match filter_to_expr(filter, ctx)?.as_str() {
                "true" => None,
                cond => Some(cond.to_string()),
            },
        },
        value,
        weight: weight.unwrap_or(1.0),
    })
}

/// A `script` as a Wagon expression.
pub(crate) fn script_to_expr(kind: &str, script: &Value) -> Result<String> {
    let source = script
        .get("source")
        .or_else(|| script.get("inline"))
        .or(Some(script))
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("`{kind}` script needs a `source`")))?;
    let lang = script
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("painless");
    match lang {
        "painless" => wagon_painless::compile_to_expr(source),
        // `kaus` is what this was called up to 1.7.
        "expression" | "wagon" | "kaus" => Ok(source.to_string()),
        other => Err(bad(format!(
            "script language `{other}` is not supported; Wagon takes \
             `painless` or its own `wagon` expressions"
        ))),
    }
}

/// `field_value_factor`: rank by a number in the document.
fn field_value_factor(spec: &Value) -> Result<String> {
    only_keys(
        "field_value_factor",
        spec,
        &["field", "factor", "modifier", "missing"],
    )?;
    let field = spec
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("`field_value_factor` needs a `field`"))?;
    let factor = spec.get("factor").and_then(Value::as_f64).unwrap_or(1.0);

    // `missing` is the value used where the document has none. Without one,
    // Elasticsearch fails the document; Wagon has no such per-document failure,
    // so a missing `missing` becomes zero, which is what an absent number is
    // worth to a ranking.
    let missing = spec.get("missing").and_then(Value::as_f64).unwrap_or(0.0);
    let raw = format!("coalesce(field({field:?}), {})", fmt(missing));

    let scaled = if (factor - 1.0).abs() < f64::EPSILON {
        raw
    } else {
        format!("(({raw}) * {})", fmt(factor))
    };

    let modifier = spec
        .get("modifier")
        .and_then(Value::as_str)
        .unwrap_or("none");
    Ok(match modifier {
        "none" => scaled,
        "log" => format!("log10({scaled})"),
        // Elasticsearch's own guard against the log of something under 1.
        "log1p" => format!("log10(1 + {scaled})"),
        "log2p" => format!("log10(2 + {scaled})"),
        "ln" => format!("ln({scaled})"),
        "ln1p" => format!("ln(1 + {scaled})"),
        "ln2p" => format!("ln(2 + {scaled})"),
        "square" => format!("(({scaled}) * ({scaled}))"),
        "sqrt" => format!("sqrt({scaled})"),
        "reciprocal" => format!("(1.0 / ({scaled}))"),
        other => {
            return Err(bad(format!(
                "`field_value_factor` modifier `{other}` is not implemented"
            )))
        }
    })
}

/// A filter as a predicate over the values a document holds.
///
/// Read by the same code as a query, so that every option means here what it
/// means there, and is refused here if it is refused there.
pub fn filter_to_expr(filter: &Value, ctx: &Ctx) -> Result<String> {
    // A list of filters means all of them, the same as a `bool` with that list
    // as its `filter`. Clients write it both ways.
    if let Value::Array(items) = filter {
        if items.is_empty() {
            return Err(bad("a `filter` list is empty, so it says nothing"));
        }
        let parts: Result<Vec<String>> = items.iter().map(|f| filter_to_expr(f, ctx)).collect();
        return Ok(format!("({})", parts?.join(" && ")));
    }
    let query = translate_query_at(filter, ctx)?;
    predicate(&query)
}

fn predicate(q: &Query) -> Result<String> {
    let kind = match q {
        Query::MatchAll => return Ok("true".into()),
        Query::MatchNone => return Ok("false".into()),
        // `any` and `intersects` and not `==`: a field may hold several
        // values, and one of them is enough.
        Query::Term {
            field,
            value,
            case_insensitive: false,
        } => return Ok(format!("any(field({field:?}), {})", literal(value)?)),
        Query::Terms { field, values } => {
            let listed: Result<Vec<String>> = values.iter().map(literal).collect();
            return Ok(format!(
                "intersects(field({field:?}), [{}])",
                listed?.join(", ")
            ));
        }
        Query::Range {
            field,
            gte,
            gt,
            lte,
            lt,
        } => {
            let mut parts = Vec::new();
            for (bound, op) in [(gte, ">="), (gt, ">"), (lte, "<="), (lt, "<")] {
                if let Some(bound) = bound {
                    parts.push(format!("field({field:?}) {op} {}", literal(bound)?));
                }
            }
            if parts.is_empty() {
                return Err(bad(format!("`range` on `{field}` has no bounds")));
            }
            return Ok(format!("({})", parts.join(" && ")));
        }
        Query::Exists { field } => return Ok(format!("(size(field({field:?})) > 0)")),
        // Neither changes what matches.
        Query::Boost { query, .. } | Query::ConstScore { query, .. } => return predicate(query),
        Query::Bool {
            must,
            should,
            filter,
            must_not,
            minimum_should_match,
        } => {
            let mut parts = Vec::new();
            for c in must.iter().chain(filter) {
                parts.push(predicate(c)?);
            }
            for c in must_not {
                parts.push(format!("!({})", predicate(c)?));
            }
            // Beside something that has to match, `should` only adds to a
            // score, and a filter has none.
            let optional = !(must.is_empty() && filter.is_empty());
            let required = minimum_should_match.unwrap_or(i32::from(!optional));
            let shoulds = should.iter().map(predicate).collect::<Result<Vec<_>>>()?;
            if !shoulds.is_empty() {
                match (required, optional) {
                    (..=0, true) => {}
                    (..=1, _) => parts.push(format!("({})", shoulds.join(" || "))),
                    (n, _) => {
                        let met: Vec<String> =
                            shoulds.iter().map(|c| format!("(({c}) ? 1 : 0)")).collect();
                        parts.push(format!("(({}) >= {n})", met.join(" + ")));
                    }
                }
            }
            if parts.is_empty() {
                return Err(bad("a `bool` filter has no clauses"));
            }
            return Ok(format!("({})", parts.join(" && ")));
        }
        Query::Term { .. } => "term` with `case_insensitive",
        Query::Match { .. } => "match",
        Query::MultiMatch { .. } => "multi_match",
        Query::Phrase { .. } => "match_phrase",
        Query::PhrasePrefix { .. } => "match_phrase_prefix",
        Query::MatchBoolPrefix { .. } => "match_bool_prefix",
        Query::DisMax { .. } => "dis_max",
        Query::Prefix { .. } => "prefix",
        Query::Fuzzy { .. } => "fuzzy",
        Query::Regexp { .. } => "regexp",
        Query::Wildcard { .. } => "wildcard",
        Query::Knn { .. } => "knn",
        Query::ScriptScore { .. } | Query::ScriptFilter { .. } => "script_score",
    };
    Err(bad(format!(
        "`{kind}` cannot be used as a `function_score` filter. Wagon scores \
         with expressions over the values a document holds, and `{kind}` \
         asks which documents *match*, which an expression cannot answer. \
         Move it into the `query` instead, where it is a query like any other"
    )))
}

fn literal(v: &wagon_core::Value) -> Result<String> {
    use wagon_core::Value as V;
    Ok(match v {
        V::Str(s) => format!("{s:?}"),
        V::I64(n) => n.to_string(),
        V::U64(n) => n.to_string(),
        V::F64(n) => fmt(*n),
        V::Bool(b) => b.to_string(),
        V::Null => "null".into(),
        other => return Err(bad(format!("{other:?} is not a value a filter can test"))),
    })
}

/// A float that always reads back as a float, so that integer division cannot
/// creep into an expression that meant to scale a score.
fn fmt(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.1}")
    } else {
        v.to_string()
    }
}

fn bad(msg: impl Into<String>) -> WagonError {
    WagonError::Query(msg.into())
}

#[cfg(test)]
mod tests;
