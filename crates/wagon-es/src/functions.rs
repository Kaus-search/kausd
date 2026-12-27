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
use wagon_core::{Result, WagonError};

/// Build one scoring expression from a `functions` array.
///
/// `score_mode` says how the functions combine with each other; the caller
/// handles `boost_mode`, which says how the result combines with the query.
pub fn functions_to_expr(functions: &[Value], score_mode: &str) -> Result<String> {
    if functions.is_empty() {
        return Err(bad("`function_score` has an empty `functions` list"));
    }

    // What a filtered function contributes where its filter does not match: the
    // value that leaves the combination unchanged.
    let (joiner, identity) = match score_mode {
        "multiply" => (" * ", "1.0"),
        "sum" => (" + ", "0.0"),
        "first" => (" * ", "1.0"),
        other => {
            return Err(bad(format!(
                "score_mode `{other}` is not implemented; Wagon combines functions \
                 with `multiply` or `sum`"
            )))
        }
    };

    // `first` means the first function whose filter matches, which is not the
    // same as combining them.
    let functions = if score_mode == "first" {
        &functions[..1]
    } else {
        functions
    };

    let parts: Result<Vec<String>> = functions
        .iter()
        .map(|f| one_function(f, identity))
        .collect();
    Ok(format!("({})", parts?.join(joiner)))
}

fn one_function(f: &Value, identity: &str) -> Result<String> {
    let weight = f.get("weight").and_then(Value::as_f64);

    let value = if let Some(fvf) = f.get("field_value_factor") {
        let expr = field_value_factor(fvf)?;
        match weight {
            Some(w) => format!("(({expr}) * {})", fmt(w)),
            None => expr,
        }
    } else if let Some(w) = weight {
        fmt(w)
    } else {
        let named: Vec<&str> = f
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        return Err(bad(format!(
            "this `function_score` function has neither a `weight` nor a \
             `field_value_factor`, and so says nothing about a score. It carries \
             {named:?}; Wagon implements `weight`, `field_value_factor` and \
             `script_score`"
        )));
    };

    match f.get("filter") {
        Some(filter) => {
            let cond = filter_to_expr(filter)?;
            Ok(format!("(({cond}) ? {value} : {identity})"))
        }
        None => Ok(value),
    }
}

/// `field_value_factor`: rank by a number in the document.
fn field_value_factor(spec: &Value) -> Result<String> {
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
pub fn filter_to_expr(filter: &Value) -> Result<String> {
    // A list of filters means all of them, the same as a `bool` with that list
    // as its `filter`. Clients write it both ways.
    if let Value::Array(items) = filter {
        if items.is_empty() {
            return Err(bad("a `filter` list is empty, so it says nothing"));
        }
        let parts: Result<Vec<String>> = items.iter().map(filter_to_expr).collect();
        return Ok(format!("({})", parts?.join(" && ")));
    }
    let obj = filter
        .as_object()
        .ok_or_else(|| bad("a `filter` must be an object or a list of them"))?;
    let (kind, body) = obj
        .iter()
        .next()
        .ok_or_else(|| bad("a `filter` must name a query"))?;

    match kind.as_str() {
        "match_all" => Ok("true".into()),
        "match_none" => Ok("false".into()),
        "term" => {
            let (field, v) = single(body, "term")?;
            Ok(format!("(field({field:?}) == {})", literal(&v)?))
        }
        "terms" => {
            let (field, v) = single(body, "terms")?;
            let items = v
                .as_array()
                .ok_or_else(|| bad("`terms` needs an array of values"))?;
            let listed: Result<Vec<String>> = items.iter().map(literal).collect();
            Ok(format!(
                "contains([{}], field({field:?}))",
                listed?.join(", ")
            ))
        }
        "range" => {
            let (field, v) = single(body, "range")?;
            let mut parts = Vec::new();
            for (key, op) in [("gte", ">="), ("gt", ">"), ("lte", "<="), ("lt", "<")] {
                if let Some(bound) = v.get(key) {
                    parts.push(format!("field({field:?}) {op} {}", literal(bound)?));
                }
            }
            if parts.is_empty() {
                return Err(bad(format!("`range` on `{field}` has no bounds")));
            }
            Ok(format!("({})", parts.join(" && ")))
        }
        "exists" => {
            let field = body
                .get("field")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("`exists` needs a `field`"))?;
            Ok(format!("(size(field({field:?})) > 0)"))
        }
        "bool" => {
            let mut parts = Vec::new();
            for key in ["must", "filter"] {
                for c in clause_list(body.get(key)) {
                    parts.push(filter_to_expr(c)?);
                }
            }
            for c in clause_list(body.get("must_not")) {
                parts.push(format!("!({})", filter_to_expr(c)?));
            }
            let shoulds: Result<Vec<String>> = clause_list(body.get("should"))
                .into_iter()
                .map(filter_to_expr)
                .collect();
            let shoulds = shoulds?;
            if !shoulds.is_empty() {
                parts.push(format!("({})", shoulds.join(" || ")));
            }
            if parts.is_empty() {
                return Err(bad("a `bool` filter has no clauses"));
            }
            Ok(format!("({})", parts.join(" && ")))
        }
        other => Err(bad(format!(
            "`{other}` cannot be used as a `function_score` filter. Wagon scores \
             with expressions over the values a document holds, and `{other}` \
             asks which documents *match*, which an expression cannot answer. \
             Move it into the `query` instead, where it is a query like any other"
        ))),
    }
}

fn clause_list(v: Option<&Value>) -> Vec<&Value> {
    match v {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(one) => vec![one],
    }
}

fn single(body: &Value, kind: &str) -> Result<(String, Value)> {
    let obj = body
        .as_object()
        .ok_or_else(|| bad(format!("`{kind}` must name a field")))?;
    let (field, v) = obj
        .iter()
        .next()
        .ok_or_else(|| bad(format!("`{kind}` names no field")))?;
    // `{"term": {"f": {"value": 1}}}` is the long spelling.
    let v = match v.get("value") {
        Some(inner) => inner.clone(),
        None => v.clone(),
    };
    Ok((field.clone(), v))
}

fn literal(v: &Value) -> Result<String> {
    Ok(match v {
        Value::String(s) => format!("{s:?}"),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        other => return Err(bad(format!("{other} is not a value a filter can test"))),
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
